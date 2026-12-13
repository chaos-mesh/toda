mod async_fs;
mod errors;
mod generation;
mod reply;
pub mod runtime;
mod utils;

use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, OsStr, OsString};
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use async_fs::{AsyncFileSystem, AsyncFileSystemImpl};
use async_trait::async_trait;
use derive_more::{Deref, DerefMut, From};
pub use errors::{HookFsError as Error, Result};
use fuser::*;
use generation::{BackingIdentity, IdentityProber};
use libc::{
    c_void, fgetxattr, flistxattr, fremovexattr, fsetxattr, lgetxattr, llistxattr, lremovexattr,
    lsetxattr,
};
use nix::dir;
use nix::errno::Errno;
use nix::fcntl::{open, readlink, renameat2, AtFlags, OFlag, RenameFlags, AT_FDCWD};
use nix::sys::{stat, statfs};
use nix::unistd::{
    close, fchown, fchownat, fsync, ftruncate, linkat, mkdir, symlinkat, truncate, unlink,
    AccessFlags, Gid, Uid,
};
pub use reply::Reply;
use reply::*;
use runtime::spawn_blocking;
use slab::Slab;
use tokio::sync::{RwLock, RwLockReadGuard};
use tracing::{debug, error, instrument, trace};
use utils::*;

use crate::injector::{Injector, Method, MultiInjector};

const FUSE_ROOT_ID: u64 = 1;

// use fuse::consts::FOPEN_DIRECT_IO;

macro_rules! inject {
    ($self:ident, $method:ident, $path:expr) => {
        if $self.enable_injection.load(Ordering::SeqCst) {
            $self
                .injector
                .read()
                .await
                .inject(&Method::$method, $self.rebuild_path($path)?.as_path())
                .await?;
        }
    };
}

macro_rules! inject_with_ino {
    ($self:ident, $method:ident, $ino:ident) => {{
        let inode_map = $self.inode_map.read().await;
        if let Ok(path) = inode_map.get_path($ino) {
            let path = path.to_owned();
            trace!("getting attr from path {}", path.display());
            drop(inode_map);
            inject!($self, $method, &path);
        }
    }};
}

macro_rules! inject_with_fh {
    ($self:ident, $method:ident, $fh:ident) => {{
        let opened_files = $self.opened_files.read().await;
        if let Ok(file) = opened_files.get($fh as usize) {
            let path = file.original_path().to_owned();
            drop(opened_files);
            inject!($self, $method, &path);
        }
    }};
}

macro_rules! inject_write_data {
    ($self:ident, $fh:ident, $data:ident) => {{
        let opened_files = $self.opened_files.read().await;
        if let Ok(file) = opened_files.get($fh as usize) {
            let path = file.original_path().to_owned();
            trace!("Write data before inject {:?}", $data);
            $self
                .injector
                .read()
                .await
                .inject_write_data($self.rebuild_path(path)?.as_path(), &mut $data)?;
            trace!("Write data after inject {:?}", $data);
        }
    }};
}

macro_rules! inject_with_dir_fh {
    ($self:ident, $method:ident, $fh:ident) => {{
        let opened_dirs = $self.opened_dirs.read().await;
        if let Ok(dir) = opened_dirs.get($fh as usize) {
            let path = dir.original_path().to_owned();
            drop(opened_dirs);
            inject!($self, $method, &path);
        }
    }};
}

macro_rules! inject_with_parent_and_name {
    ($self:ident, $method:ident, $parent:ident, $name:expr) => {{
        let inode_map = $self.inode_map.read().await;
        if let Ok(parent_path) = inode_map.get_path($parent) {
            let old_path = parent_path.join($name);
            trace!("get path: {}", old_path.display());
            drop(inode_map);
            inject!($self, $method, old_path.as_path());
        }
    }};
}

macro_rules! inject_attr {
    ($self:ident, $attr:ident, $path:expr) => {
        if $self.enable_injection.load(Ordering::SeqCst) {
            $self
                .injector
                .read()
                .await
                .inject_attr(&mut $attr, $self.rebuild_path($path)?.as_path());
        }
    };
}

macro_rules! inject_reply {
    ($self:ident, $method:ident, $path:expr, $reply:ident, $reply_typ:ident) => {
        if $self.enable_injection.load(Ordering::SeqCst) {
            trace!("before inject {:?}", $reply);
            $self.injector.read().await.inject_reply(
                &Method::$method,
                $self.rebuild_path($path)?.as_path(),
                &mut Reply::$reply_typ(&mut $reply),
            )?;
            trace!("after inject {:?}", $reply);
        }
    };
}

#[derive(Debug)]
pub struct HookFs {
    mount_path: PathBuf,
    original_path: PathBuf,

    enable_injection: AtomicBool,

    opened_files: RwLock<FhMap<File>>,

    opened_dirs: RwLock<FhMap<Dir>>,

    pub injector: RwLock<MultiInjector>,

    // Coordinates path-mutating operations (rename/unlink/rmdir) with non-blocking open().
    path_op_lock: RwLock<()>,

    // map from inode to real path
    inode_map: RwLock<InodeMap>,

    prober: Arc<IdentityProber>,
}

type BackingKey = (u64, u64);

const VIRTUAL_INO_BASE: u64 = (1u64 << 63) + 1;
const MAX_RETAINED_VIRTUAL_IDS: usize = 65_536;
const MAX_RETIRED_FALLBACK_GENERATIONS: usize = 65_536;

#[derive(Debug)]
struct Node {
    pub ref_count: u64,
    pub generation: u64,
    backing_dev: u64,
    backing_ino: u64,
    kind: FileType,
    identity: BackingIdentity,
    unlinked: bool,
    // TODO: optimize paths with a combination data structure
    paths: Vec<PathBuf>,
}

impl Default for Node {
    fn default() -> Self {
        Self {
            ref_count: 0,
            generation: 0,
            backing_dev: 0,
            backing_ino: 0,
            kind: FileType::RegularFile,
            identity: BackingIdentity::None,
            unlinked: false,
            paths: Vec::new(),
        }
    }
}

impl Node {
    fn get_path(&self) -> Option<&Path> {
        self.paths.last().map(|item| item.as_path())
    }

    fn insert(&mut self, path: PathBuf) {
        for p in self.paths.iter() {
            if p == &path {
                return;
            }
        }

        self.paths.push(path);
    }

    fn remove(&mut self, path: &Path) {
        self.paths.retain(|x| x != path);
    }
}

struct EntryRegistration {
    overridden_ino: Option<u64>,
    backing_dev: u64,
    backing_ino: u64,
    kind: FileType,
    path: PathBuf,
    identity: BackingIdentity,
    exclusive_create: bool,
    already_unlinked: bool,
}

struct EntryMeta {
    backing_dev: u64,
    backing_ino: u64,
    raw_nlink: libc::nlink_t,
    identity: BackingIdentity,
}

struct OpenTarget {
    paths: Vec<PathBuf>,
    generation: u64,
    backing_dev: u64,
    backing_ino: u64,
    kind: FileType,
}

#[derive(Clone, Copy, Debug)]
struct FallbackGenerationState {
    generation: u32,
    retired: bool,
}

#[derive(Debug)]
struct InodeMap {
    nodes: HashMap<u64, Node>,
    backing_to_fuse: HashMap<BackingKey, u64>,
    virtual_nodeids: HashMap<BackingKey, u64>,
    fallback_generations: HashMap<BackingKey, FallbackGenerationState>,
    fallback_retired_order: VecDeque<BackingKey>,
    fallback_live_order: VecDeque<BackingKey>,
    primary_dev: Option<u64>,
    root_backing: Option<BackingKey>,
}

impl InodeMap {
    fn new<P: AsRef<Path>>(original_path: P) -> Self {
        let root_stat = stat::lstat(original_path.as_ref()).ok();
        let primary_dev = root_stat.map(|s| s.st_dev);
        let root_backing = root_stat.map(|s| (s.st_dev, s.st_ino));
        let (backing_dev, backing_ino) = root_backing.unwrap_or((0, 0));

        let mut nodes = HashMap::new();
        nodes.insert(
            FUSE_ROOT_ID,
            Node {
                ref_count: 1,
                generation: 0,
                backing_dev,
                backing_ino,
                kind: FileType::Directory,
                identity: BackingIdentity::None,
                unlinked: false,
                paths: vec![original_path.as_ref().to_owned()],
            },
        );
        Self {
            nodes,
            backing_to_fuse: HashMap::new(),
            virtual_nodeids: HashMap::new(),
            fallback_generations: HashMap::new(),
            fallback_retired_order: VecDeque::new(),
            fallback_live_order: VecDeque::new(),
            primary_dev,
            root_backing,
        }
    }

    fn probe_virtual_ino(&self, key: BackingKey) -> u64 {
        let mut candidate = generation::derive_virtual_ino(key.0, key.1);
        loop {
            let slot_usable = self
                .nodes
                .get(&candidate)
                .is_none_or(|n| (n.backing_dev, n.backing_ino) == key);
            if candidate >= VIRTUAL_INO_BASE && slot_usable {
                return candidate;
            }
            candidate = if candidate == u64::MAX {
                VIRTUAL_INO_BASE
            } else {
                candidate + 1
            };
        }
    }

    fn avoid_collision(candidate: u32, avoid: Option<u64>) -> u64 {
        let candidate = if candidate == 0 { 1 } else { candidate };
        let val = u64::from(candidate);
        if Some(val) == avoid {
            let next = if candidate == u32::MAX {
                1
            } else {
                candidate + 1
            };
            u64::from(next)
        } else {
            val
        }
    }

    fn compact_fallback_order(&mut self, retired: bool) {
        let queue = if retired {
            &mut self.fallback_retired_order
        } else {
            &mut self.fallback_live_order
        };
        if queue.len() <= MAX_RETIRED_FALLBACK_GENERATIONS * 2 {
            return;
        }
        let mut seen = std::collections::HashSet::with_capacity(self.fallback_generations.len());
        let mut compacted = VecDeque::with_capacity(self.fallback_generations.len());
        for key in queue.drain(..) {
            if self
                .fallback_generations
                .get(&key)
                .is_some_and(|entry| entry.retired == retired)
                && seen.insert(key)
            {
                compacted.push_back(key);
            }
        }
        *queue = compacted;
    }

    fn record_fallback_state(&mut self, key: BackingKey, state: FallbackGenerationState) {
        if let Some(existing) = self.fallback_generations.get_mut(&key) {
            let changed_kind = existing.retired != state.retired;
            *existing = state;
            if changed_kind {
                if state.retired {
                    self.fallback_retired_order.push_back(key);
                    self.compact_fallback_order(true);
                } else {
                    self.fallback_live_order.push_back(key);
                    self.compact_fallback_order(false);
                }
            }
            return;
        }
        while self.fallback_generations.len() >= MAX_RETIRED_FALLBACK_GENERATIONS {
            let mut evicted = false;
            while let Some(oldest) = self.fallback_retired_order.pop_front() {
                if self
                    .fallback_generations
                    .get(&oldest)
                    .is_some_and(|entry| entry.retired)
                {
                    self.fallback_generations.remove(&oldest);
                    evicted = true;
                    break;
                }
            }
            if evicted {
                continue;
            }
            while let Some(oldest) = self.fallback_live_order.pop_front() {
                if self
                    .fallback_generations
                    .get(&oldest)
                    .is_some_and(|entry| !entry.retired)
                {
                    self.fallback_generations.remove(&oldest);
                    evicted = true;
                    break;
                }
            }
            if !evicted {
                break;
            }
        }
        self.fallback_generations.insert(key, state);
        if state.retired {
            self.fallback_retired_order.push_back(key);
            self.compact_fallback_order(true);
        } else {
            self.fallback_live_order.push_back(key);
            self.compact_fallback_order(false);
        }
    }

    fn derive_generation(
        &mut self,
        identity: &BackingIdentity,
        key: BackingKey,
        exclusive_create: bool,
        avoid: Option<u64>,
    ) -> u64 {
        match identity {
            BackingIdentity::FileHandle(handle) => {
                Self::avoid_collision(generation::derive_generation_from_handle(handle), avoid)
            }
            BackingIdentity::IoctlVersion(version) => Self::avoid_collision(*version, avoid),
            BackingIdentity::None => match self.fallback_generations.get(&key).copied() {
                None => {
                    let base = generation::derive_fallback_base_generation(key.0, key.1);
                    if avoid.is_none() {
                        u64::from(base)
                    } else {
                        let next = Self::avoid_collision(base, avoid);
                        self.record_fallback_state(
                            key,
                            FallbackGenerationState {
                                generation: next as u32,
                                retired: false,
                            },
                        );
                        next
                    }
                }
                Some(state) => {
                    if state.retired
                        || exclusive_create
                        || Some(u64::from(state.generation)) == avoid
                    {
                        let candidate = if state.generation == u32::MAX {
                            1
                        } else {
                            state.generation + 1
                        };
                        let next = Self::avoid_collision(candidate, avoid);
                        self.record_fallback_state(
                            key,
                            FallbackGenerationState {
                                generation: next as u32,
                                retired: false,
                            },
                        );
                        next
                    } else {
                        u64::from(state.generation)
                    }
                }
            },
        }
    }

    fn resolve_existing_fuse_ino(
        &self,
        backing_dev: u64,
        backing_ino: u64,
        overridden_ino: Option<u64>,
    ) -> Option<u64> {
        if overridden_ino.is_some() {
            return overridden_ino;
        }
        if let Some(&fuse_ino) = self.backing_to_fuse.get(&(backing_dev, backing_ino)) {
            return Some(fuse_ino);
        }
        if self.primary_dev == Some(backing_dev)
            && backing_ino != FUSE_ROOT_ID
            && self.nodes.get(&backing_ino).is_some_and(|node| {
                node.backing_dev == backing_dev && node.backing_ino == backing_ino
            })
        {
            return Some(backing_ino);
        }
        None
    }

    fn resolve_readdir_ino(&self, backing_dev: u64, backing_ino: u64) -> u64 {
        let key = (backing_dev, backing_ino);
        if self.root_backing == Some(key) {
            return backing_ino;
        }
        if let Some(&existing) = self.backing_to_fuse.get(&key) {
            return existing;
        }
        if self.primary_dev == Some(backing_dev) && backing_ino != FUSE_ROOT_ID {
            let slot_usable = self
                .nodes
                .get(&backing_ino)
                .is_none_or(|n| (n.backing_dev, n.backing_ino) == key);
            if slot_usable {
                return backing_ino;
            }
        }
        if let Some(&vid) = self.virtual_nodeids.get(&key) {
            let slot_usable = self
                .nodes
                .get(&vid)
                .is_none_or(|n| (n.backing_dev, n.backing_ino) == key);
            if slot_usable {
                return vid;
            }
        }
        self.probe_virtual_ino(key)
    }

    fn resolve_or_assign_fuse_ino(
        &mut self,
        backing_dev: u64,
        backing_ino: u64,
        overridden_ino: Option<u64>,
    ) -> u64 {
        if let Some(ino) = overridden_ino {
            return ino;
        }
        let key = (backing_dev, backing_ino);
        if let Some(&existing) = self.backing_to_fuse.get(&key) {
            return existing;
        }
        if self.primary_dev.is_none() {
            self.primary_dev = Some(backing_dev);
        }
        if self.primary_dev == Some(backing_dev)
            && backing_ino != FUSE_ROOT_ID
            && self.root_backing != Some(key)
        {
            let slot_usable = self
                .nodes
                .get(&backing_ino)
                .is_none_or(|n| (n.backing_dev, n.backing_ino) == key);
            if slot_usable {
                return backing_ino;
            }
        }
        if let Some(&vid) = self.virtual_nodeids.get(&key) {
            let slot_usable = self
                .nodes
                .get(&vid)
                .is_none_or(|n| (n.backing_dev, n.backing_ino) == key);
            if slot_usable {
                return vid;
            }
        }
        let base = generation::derive_virtual_ino(backing_dev, backing_ino);
        let base_usable = self
            .nodes
            .get(&base)
            .is_none_or(|n| (n.backing_dev, n.backing_ino) == key);
        if base_usable {
            return base;
        }
        if self.virtual_nodeids.len() >= MAX_RETAINED_VIRTUAL_IDS {
            let active = &self.backing_to_fuse;
            self.virtual_nodeids.retain(|k, _| active.contains_key(k));
            if self.virtual_nodeids.len() >= MAX_RETAINED_VIRTUAL_IDS {
                self.virtual_nodeids.clear();
            }
        }
        let vid = self.probe_virtual_ino(key);
        self.virtual_nodeids.insert(key, vid);
        vid
    }

    fn get_path(&self, inode: u64) -> Result<&Path> {
        self.nodes
            .get(&inode)
            .and_then(|item| item.get_path())
            .ok_or(Error::InodeNotFound { inode })
    }

    fn get_open_target(&self, inode: u64) -> Result<OpenTarget> {
        let node = self
            .nodes
            .get(&inode)
            .ok_or(Error::InodeNotFound { inode })?;
        if node.paths.is_empty() {
            return Err(Error::InodeNotFound { inode });
        }
        Ok(OpenTarget {
            paths: node.paths.clone(),
            generation: node.generation,
            backing_dev: node.backing_dev,
            backing_ino: node.backing_ino,
            kind: node.kind,
        })
    }

    fn get_generation(&self, inode: u64) -> Option<u64> {
        self.nodes.get(&inode).map(|node| node.generation)
    }

    fn get_paths_for_generation(&self, inode: u64, generation: u64) -> Vec<PathBuf> {
        self.nodes
            .get(&inode)
            .filter(|node| node.generation == generation)
            .map(|node| node.paths.clone())
            .unwrap_or_default()
    }

    fn retire_fallback_generation(
        &mut self,
        backing_dev: u64,
        backing_ino: u64,
        current_gen: Option<u64>,
    ) {
        if backing_ino == 0 {
            return;
        }
        let key = (backing_dev, backing_ino);
        let last_gen = current_gen
            .filter(|&g| g != 0)
            .map(|g| g as u32)
            .or_else(|| self.fallback_generations.get(&key).map(|s| s.generation))
            .unwrap_or_else(|| {
                generation::derive_fallback_base_generation(backing_dev, backing_ino)
            });
        self.record_fallback_state(
            key,
            FallbackGenerationState {
                generation: last_gen,
                retired: true,
            },
        );
    }

    fn register_entry(&mut self, entry: EntryRegistration) -> (u64, u64) {
        let fuse_ino = self.resolve_or_assign_fuse_ino(
            entry.backing_dev,
            entry.backing_ino,
            entry.overridden_ino,
        );
        let backing_key = (entry.backing_dev, entry.backing_ino);

        let reuse_old_gen = match self.nodes.get(&fuse_ino) {
            Some(node) => {
                let hard_mismatch = entry.exclusive_create
                    || node.backing_dev != entry.backing_dev
                    || node.backing_ino != entry.backing_ino
                    || node.kind != entry.kind;
                let reused = if hard_mismatch {
                    true
                } else {
                    match (&node.identity, &entry.identity) {
                        (BackingIdentity::FileHandle(a), BackingIdentity::FileHandle(b)) => a != b,
                        (BackingIdentity::IoctlVersion(a), BackingIdentity::IoctlVersion(b)) => {
                            a != b
                        }
                        _ => node.unlinked && node.paths.is_empty(),
                    }
                };
                if reused {
                    Some((node.generation, (node.backing_dev, node.backing_ino)))
                } else {
                    None
                }
            }
            None => {
                let generation = self.derive_generation(
                    &entry.identity,
                    backing_key,
                    entry.exclusive_create,
                    None,
                );
                let paths = if entry.already_unlinked {
                    Vec::new()
                } else {
                    vec![entry.path]
                };
                self.nodes.insert(
                    fuse_ino,
                    Node {
                        ref_count: 1,
                        generation,
                        backing_dev: entry.backing_dev,
                        backing_ino: entry.backing_ino,
                        kind: entry.kind,
                        identity: entry.identity,
                        unlinked: entry.already_unlinked,
                        paths,
                    },
                );
                if entry.overridden_ino.is_none() {
                    self.backing_to_fuse.insert(backing_key, fuse_ino);
                }
                return (fuse_ino, generation);
            }
        };

        if let Some((old_gen, old_key)) = reuse_old_gen {
            if old_key != backing_key && self.backing_to_fuse.get(&old_key) == Some(&fuse_ino) {
                self.backing_to_fuse.remove(&old_key);
            }
            let new_gen = self.derive_generation(
                &entry.identity,
                backing_key,
                entry.exclusive_create,
                Some(old_gen),
            );
            let node = self.nodes.get_mut(&fuse_ino).expect("checked entry exists");
            // Keep ref_count additive so a delayed FORGET for the old inode cannot evict the new one.
            node.ref_count += 1;
            node.generation = new_gen;
            node.backing_dev = entry.backing_dev;
            node.backing_ino = entry.backing_ino;
            node.kind = entry.kind;
            node.identity = entry.identity;
            node.unlinked = entry.already_unlinked;
            node.paths = if entry.already_unlinked {
                Vec::new()
            } else {
                vec![entry.path]
            };
            if entry.overridden_ino.is_none() {
                self.backing_to_fuse.insert(backing_key, fuse_ino);
            }
            (fuse_ino, new_gen)
        } else {
            let node = self.nodes.get_mut(&fuse_ino).expect("checked entry exists");
            if !entry.already_unlinked {
                node.insert(entry.path);
                node.unlinked = false;
            }
            node.ref_count += 1;
            if matches!(node.identity, BackingIdentity::None)
                && !matches!(entry.identity, BackingIdentity::None)
            {
                node.identity = entry.identity;
            }
            let generation = node.generation;
            if entry.overridden_ino.is_none() {
                self.backing_to_fuse.insert(backing_key, fuse_ino);
            }
            (fuse_ino, generation)
        }
    }

    fn decrease_ref(&mut self, inode: u64, nlookup: u64) {
        if inode == FUSE_ROOT_ID {
            return;
        }
        let remove = match self.nodes.get_mut(&inode) {
            Some(node) => {
                if node.ref_count <= nlookup {
                    true
                } else {
                    node.ref_count -= nlookup;
                    false
                }
            }
            None => false,
        };
        if remove {
            if let Some(node) = self.nodes.remove(&inode) {
                let key = (node.backing_dev, node.backing_ino);
                if self.backing_to_fuse.get(&key) == Some(&inode) {
                    self.backing_to_fuse.remove(&key);
                }
            }
        }
    }

    fn mark_path_removed<P: AsRef<Path>>(&mut self, inode: u64, path: P, unlinked: bool) {
        let retired = if let Some(node) = self.nodes.get_mut(&inode) {
            node.remove(path.as_ref());
            if unlinked {
                node.unlinked = true;
                matches!(node.identity, BackingIdentity::None).then_some((
                    node.backing_dev,
                    node.backing_ino,
                    node.generation,
                ))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((backing_dev, backing_ino, generation)) = retired {
            self.retire_fallback_generation(backing_dev, backing_ino, Some(generation));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rename_path<P1: AsRef<Path>, P2: AsRef<Path>>(
        &mut self,
        inode: u64,
        old_path: P1,
        new_path: P2,
        backing_dev: u64,
        backing_ino: u64,
        kind: FileType,
        identity: BackingIdentity,
        track_backing: bool,
        same_file_noop: bool,
    ) {
        let old_path = old_path.as_ref();
        let new_path = new_path.as_ref();
        let key = (backing_dev, backing_ino);
        if let Some(node) = self.nodes.get_mut(&inode) {
            if !same_file_noop {
                node.remove(old_path);
            }
            node.insert(new_path.to_owned());
            node.unlinked = false;
            if matches!(node.identity, BackingIdentity::None)
                && !matches!(identity, BackingIdentity::None)
            {
                node.identity = identity;
            }
            if track_backing {
                self.backing_to_fuse.insert(key, inode);
            }
        }
        if kind == FileType::Directory && !same_file_noop {
            for (&node_ino, node) in self.nodes.iter_mut() {
                if node_ino == inode {
                    continue;
                }
                let mut updated = Vec::with_capacity(node.paths.len());
                for path in std::mem::take(&mut node.paths) {
                    let next = match path.strip_prefix(old_path) {
                        Ok(rel) if !rel.as_os_str().is_empty() => new_path.join(rel),
                        _ => path,
                    };
                    if !updated.contains(&next) {
                        updated.push(next);
                    }
                }
                node.paths = updated;
            }
        }
    }

    /// Updates the cached paths after `RENAME_EXCHANGE`. Both names still
    /// exist and no inode is replaced, so the two entries and everything below
    /// them swap their paths. Each path is rewritten once, so the two
    /// directions cannot overwrite each other.
    fn exchange_paths<P1: AsRef<Path>, P2: AsRef<Path>>(&mut self, old_path: P1, new_path: P2) {
        let old_path = old_path.as_ref();
        let new_path = new_path.as_ref();
        if old_path == new_path {
            return;
        }
        // `Path::join("")` appends a trailing separator, which turns a file
        // path into one that fails with `ENOTDIR`. Map the entry itself to
        // the other name without joining.
        let swap = |base: &Path, rel: &Path| {
            if rel.as_os_str().is_empty() {
                base.to_path_buf()
            } else {
                base.join(rel)
            }
        };
        for node in self.nodes.values_mut() {
            let mut updated = Vec::with_capacity(node.paths.len());
            for path in std::mem::take(&mut node.paths) {
                let next = if let Ok(rel) = path.strip_prefix(old_path) {
                    swap(new_path, rel)
                } else if let Ok(rel) = path.strip_prefix(new_path) {
                    swap(old_path, rel)
                } else {
                    path
                };
                if !updated.contains(&next) {
                    updated.push(next);
                }
            }
            node.paths = updated;
        }
    }
}

#[derive(Debug, Deref, DerefMut, From)]
struct FhMap<T>(Slab<T>);

impl<T> FhMap<T> {
    fn get(&self, key: usize) -> Result<&T> {
        self.0.get(key).ok_or(Error::FhNotFound { fh: key as u64 })
    }
}

#[derive(Debug)]
struct SharedDir {
    dir: std::sync::Mutex<dir::Dir>,
    raw_fd: RawFd,
}

impl SharedDir {
    fn new(dir: dir::Dir) -> Self {
        let raw_fd = dir.as_raw_fd();
        Self {
            dir: std::sync::Mutex::new(dir),
            raw_fd,
        }
    }
}

#[derive(Clone, Debug)]
enum SharedFd {
    File(Arc<OwnedFd>),
    Dir(Arc<SharedDir>),
}

impl SharedFd {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            SharedFd::File(fd) => fd.as_raw_fd(),
            SharedFd::Dir(dir) => dir.raw_fd,
        }
    }

    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: The Arc keeps the underlying OwnedFd / dir::Dir open for at least `&self`.
        unsafe { BorrowedFd::borrow_raw(self.as_raw_fd()) }
    }
}

#[derive(Debug)]
pub struct Dir {
    dir: Arc<SharedDir>,
    ino: u64,
    generation: u64,
    backing_dev: u64,
    parent_backing: Option<BackingKey>,
    original_path: PathBuf,
}

impl Dir {
    fn new<P: AsRef<Path>>(
        dir: dir::Dir,
        ino: u64,
        generation: u64,
        backing_dev: u64,
        parent_backing: Option<BackingKey>,
        path: P,
    ) -> Dir {
        Dir {
            dir: Arc::new(SharedDir::new(dir)),
            ino,
            generation,
            backing_dev,
            parent_backing,
            original_path: path.as_ref().to_owned(),
        }
    }
    fn original_path(&self) -> &Path {
        &self.original_path
    }
    fn clone_fd(&self) -> SharedFd {
        SharedFd::Dir(self.dir.clone())
    }
}

#[derive(Debug)]
pub struct File {
    pub fd: RawFd,
    owned_fd: Arc<OwnedFd>,
    ino: u64,
    generation: u64,
    writable: bool,
    original_path: PathBuf,
}

impl File {
    fn new<P: AsRef<Path>>(
        fd: OwnedFd,
        ino: u64,
        generation: u64,
        writable: bool,
        path: P,
    ) -> File {
        let raw_fd = fd.as_raw_fd();
        File {
            fd: raw_fd,
            owned_fd: Arc::new(fd),
            ino,
            generation,
            writable,
            original_path: path.as_ref().to_owned(),
        }
    }
    fn original_path(&self) -> &Path {
        &self.original_path
    }
    fn clone_fd(&self) -> SharedFd {
        SharedFd::File(self.owned_fd.clone())
    }
}

fn is_writable_open_flags(flags: i32) -> bool {
    matches!(flags & libc::O_ACCMODE, libc::O_WRONLY | libc::O_RDWR)
}

struct OpenDescriptor {
    fd: SharedFd,
    generation: u64,
    original_path: PathBuf,
}

enum XattrTarget<'a> {
    Path {
        path: PathBuf,
        _guard: RwLockReadGuard<'a, ()>,
    },
    Fd {
        fd: SharedFd,
        path: PathBuf,
    },
}

impl HookFs {
    pub fn new<P1: AsRef<Path>, P2: AsRef<Path>>(
        mount_path: P1,
        original_path: P2,
        injector: MultiInjector,
    ) -> HookFs {
        let inode_map = RwLock::new(InodeMap::new(original_path.as_ref()));

        HookFs {
            mount_path: mount_path.as_ref().to_owned(),
            original_path: original_path.as_ref().to_owned(),
            opened_files: RwLock::new(FhMap::from(Slab::new())),
            opened_dirs: RwLock::new(FhMap::from(Slab::new())),
            injector: RwLock::new(injector),
            path_op_lock: RwLock::new(()),
            inode_map,
            prober: Arc::new(IdentityProber::new()),
            enable_injection: AtomicBool::from(false),
        }
    }

    pub fn enable_injection(&self) {
        self.enable_injection.store(true, Ordering::SeqCst);
    }

    pub fn disable_injection(&self) {
        self.enable_injection.store(false, Ordering::SeqCst);

        // TODO: create a standalone runtime only for interrupt is too ugly.
        //       this RWLock is actually redundant, and the injector is rarely written.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let injector = self.injector.read().await;
            injector.interrupt();
        });
    }

    pub fn rebuild_path<P: AsRef<Path>>(&self, path: P) -> Result<PathBuf> {
        let path_tail = path.as_ref().strip_prefix(self.original_path.as_path())?;
        let path = self.mount_path.join(path_tail);

        Ok(path)
    }
}

impl HookFs {
    async fn get_file_attr(&self, ino: u64, path: &Path) -> Result<FileAttr> {
        let mut attr = async_stat(path)
            .await
            .map(convert_libc_stat_to_fuse_stat)??;
        if ino != FUSE_ROOT_ID {
            attr.ino = INodeNo(ino);
        }

        trace!("before inject attr {:?}", &attr);
        inject_attr!(self, attr, path);
        trace!("after inject attr {:?}", &attr);

        Ok(attr)
    }

    async fn lstat_live_target(target: OpenTarget) -> Result<(stat::FileStat, PathBuf)> {
        let paths = target.paths;
        let backing_dev = target.backing_dev;
        let backing_ino = target.backing_ino;
        spawn_blocking(move || -> Result<(stat::FileStat, PathBuf)> {
            let check_identity = paths.len() > 1 && backing_ino != 0;
            let mut last_err = None;
            for candidate in paths.into_iter().rev() {
                match stat::lstat(&candidate) {
                    Ok(st) => {
                        if check_identity && (st.st_dev != backing_dev || st.st_ino != backing_ino)
                        {
                            last_err = Some(Error::Sys(Errno::ENOENT));
                            continue;
                        }
                        return Ok((st, candidate));
                    }
                    Err(Errno::ENOENT) => {
                        last_err = Some(Error::Sys(Errno::ENOENT));
                    }
                    Err(err) => return Err(Error::Sys(err)),
                }
            }
            Err(last_err.unwrap_or(Error::Sys(Errno::ENOENT)))
        })
        .await?
    }

    async fn resolve_live_path(&self, ino: u64) -> Result<PathBuf> {
        let target = self.inode_map.read().await.get_open_target(ino)?;
        let paths = target.paths;
        let backing_dev = target.backing_dev;
        let backing_ino = target.backing_ino;
        if paths.len() == 1 || backing_ino == 0 {
            return paths
                .into_iter()
                .next_back()
                .ok_or(Error::InodeNotFound { inode: ino });
        }
        spawn_blocking(move || -> Result<PathBuf> {
            let mut last_err = None;
            for candidate in paths.into_iter().rev() {
                match stat::lstat(&candidate) {
                    Ok(st) if st.st_dev == backing_dev && st.st_ino == backing_ino => {
                        return Ok(candidate);
                    }
                    Ok(_) | Err(Errno::ENOENT) => {
                        last_err = Some(Error::Sys(Errno::ENOENT));
                    }
                    Err(err) => return Err(Error::Sys(err)),
                }
            }
            Err(last_err.unwrap_or(Error::Sys(Errno::ENOENT)))
        })
        .await?
    }

    async fn inspect_entry_path(&self, path: &Path) -> Result<(FileAttr, EntryMeta)> {
        let path_clone = path.to_path_buf();
        let prober = self.prober.clone();
        let raw_entry = spawn_blocking(move || prober.inspect_path(&path_clone)).await??;
        let meta = EntryMeta {
            backing_dev: raw_entry.stat.st_dev,
            backing_ino: raw_entry.stat.st_ino,
            raw_nlink: raw_entry.stat.st_nlink,
            identity: raw_entry.identity,
        };
        let mut attr = convert_libc_stat_to_fuse_stat(raw_entry.stat)?;

        trace!("before inject attr {:?}", &attr);
        inject_attr!(self, attr, path);
        trace!("after inject attr {:?}", &attr);

        Ok((attr, meta))
    }

    async fn inspect_entry_fd(
        &self,
        fd: OwnedFd,
        path: &Path,
    ) -> Result<(OwnedFd, FileAttr, EntryMeta)> {
        let prober = self.prober.clone();
        let (fd, raw_entry) = spawn_blocking(move || {
            let entry = prober.inspect_fd(fd.as_raw_fd())?;
            Ok::<_, Error>((fd, entry))
        })
        .await??;
        let meta = EntryMeta {
            backing_dev: raw_entry.stat.st_dev,
            backing_ino: raw_entry.stat.st_ino,
            raw_nlink: raw_entry.stat.st_nlink,
            identity: raw_entry.identity,
        };
        let mut attr = convert_libc_stat_to_fuse_stat(raw_entry.stat)?;

        trace!("before inject attr {:?}", &attr);
        inject_attr!(self, attr, path);
        trace!("after inject attr {:?}", &attr);

        Ok((fd, attr, meta))
    }

    async fn inject_method(&self, method: &Method, path: &Path) -> Result<()> {
        if self.enable_injection.load(Ordering::SeqCst) {
            self.injector
                .read()
                .await
                .inject(method, self.rebuild_path(path)?.as_path())
                .await?;
        }
        Ok(())
    }

    async fn lookup_open_descriptor_by_fh(&self, ino: u64, fh: u64) -> Option<OpenDescriptor> {
        {
            let opened_files = self.opened_files.read().await;
            if let Ok(file) = opened_files.get(fh as usize) {
                if file.ino == ino {
                    return Some(OpenDescriptor {
                        fd: file.clone_fd(),
                        generation: file.generation,
                        original_path: file.original_path().to_owned(),
                    });
                }
            }
        }
        {
            let opened_dirs = self.opened_dirs.read().await;
            if let Ok(dir) = opened_dirs.get(fh as usize) {
                if dir.ino == ino {
                    return Some(OpenDescriptor {
                        fd: dir.clone_fd(),
                        generation: dir.generation,
                        original_path: dir.original_path().to_owned(),
                    });
                }
            }
        }
        None
    }

    async fn lookup_open_descriptor_by_ino(
        &self,
        ino: u64,
        current_gen: Option<u64>,
        prefer_writable: bool,
    ) -> Option<OpenDescriptor> {
        {
            let opened_files = self.opened_files.read().await;
            let matched = if prefer_writable {
                opened_files
                    .iter()
                    .find_map(|(_, file)| {
                        (file.ino == ino
                            && file.writable
                            && current_gen.is_none_or(|gen| file.generation == gen))
                        .then_some(file)
                    })
                    .or_else(|| {
                        opened_files.iter().find_map(|(_, file)| {
                            (file.ino == ino
                                && current_gen.is_none_or(|gen| file.generation == gen))
                            .then_some(file)
                        })
                    })
            } else {
                opened_files.iter().find_map(|(_, file)| {
                    (file.ino == ino && current_gen.is_none_or(|gen| file.generation == gen))
                        .then_some(file)
                })
            };
            if let Some(file) = matched {
                return Some(OpenDescriptor {
                    fd: file.clone_fd(),
                    generation: file.generation,
                    original_path: file.original_path().to_owned(),
                });
            }
        }
        {
            let opened_dirs = self.opened_dirs.read().await;
            let matched = opened_dirs.iter().find_map(|(_, dir)| {
                (dir.ino == ino && current_gen.is_none_or(|gen| dir.generation == gen))
                    .then_some(dir)
            });
            if let Some(dir) = matched {
                return Some(OpenDescriptor {
                    fd: dir.clone_fd(),
                    generation: dir.generation,
                    original_path: dir.original_path().to_owned(),
                });
            }
        }
        None
    }

    async fn lookup_open_descriptor(
        &self,
        ino: u64,
        fh: Option<u64>,
        current_gen: Option<u64>,
        prefer_writable: bool,
    ) -> Option<OpenDescriptor> {
        if let Some(fh) = fh {
            if let Some(desc) = self.lookup_open_descriptor_by_fh(ino, fh).await {
                return Some(desc);
            }
        }
        self.lookup_open_descriptor_by_ino(ino, current_gen, prefer_writable)
            .await
    }

    async fn resolve_descriptor_filter_path(
        &self,
        ino: u64,
        file_generation: u64,
        fd: SharedFd,
        fallback_path: PathBuf,
    ) -> Result<(SharedFd, PathBuf)> {
        let paths = self
            .inode_map
            .read()
            .await
            .get_paths_for_generation(ino, file_generation);
        spawn_blocking(move || -> Result<_> {
            let descriptor_stat = stat::fstat(fd.as_fd())?;
            let path = paths
                .into_iter()
                .rev()
                .find(|path| {
                    stat::lstat(path).is_ok_and(|candidate_stat| {
                        candidate_stat.st_dev == descriptor_stat.st_dev
                            && candidate_stat.st_ino == descriptor_stat.st_ino
                    })
                })
                .unwrap_or(fallback_path);
            Ok((fd, path))
        })
        .await?
    }

    async fn lookup_statfs_path(&self, ino: u64) -> PathBuf {
        let current_gen = {
            let inode_map = self.inode_map.read().await;
            if let Ok(path) = inode_map.get_path(ino) {
                return path.to_owned();
            }
            inode_map.get_generation(ino)
        };
        {
            let opened_files = self.opened_files.read().await;
            if let Some(path) = opened_files.iter().find_map(|(_, file)| {
                (file.ino == ino && current_gen.is_none_or(|gen| file.generation == gen))
                    .then(|| file.original_path().to_owned())
            }) {
                return path;
            }
        }
        {
            let opened_dirs = self.opened_dirs.read().await;
            if let Some(path) = opened_dirs.iter().find_map(|(_, dir)| {
                (dir.ino == ino && current_gen.is_none_or(|gen| dir.generation == gen))
                    .then(|| dir.original_path().to_owned())
            }) {
                return path;
            }
        }
        self.original_path.clone()
    }

    async fn resolve_xattr_target(&self, ino: u64, method: &Method) -> Result<XattrTarget<'_>> {
        let maybe_path = self
            .inode_map
            .read()
            .await
            .get_path(ino)
            .ok()
            .map(Path::to_owned);
        let injected = if let Some(path) = maybe_path {
            self.inject_method(method, &path).await?;
            true
        } else {
            false
        };

        let path_guard = self.path_op_lock.read().await;
        match self.resolve_live_path(ino).await {
            Ok(path) => Ok(XattrTarget::Path {
                path,
                _guard: path_guard,
            }),
            Err(Error::InodeNotFound { .. }) | Err(Error::Sys(Errno::ENOENT)) => {
                drop(path_guard);
                let current_gen = self.inode_map.read().await.get_generation(ino);
                if let Some(desc) = self
                    .lookup_open_descriptor_by_ino(ino, current_gen, false)
                    .await
                {
                    let (fd, path) = self
                        .resolve_descriptor_filter_path(
                            ino,
                            desc.generation,
                            desc.fd,
                            desc.original_path,
                        )
                        .await?;
                    if !injected {
                        self.inject_method(method, &path).await?;
                    }
                    Ok(XattrTarget::Fd { fd, path })
                } else {
                    Err(Error::InodeNotFound { inode: ino })
                }
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn setattr_by_path(
        &self,
        ino: u64,
        path: &Path,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
    ) -> Result<FileAttr> {
        if uid.is_some() || gid.is_some() {
            async_lchown(path, uid, gid).await?;
        }

        if let Some(mode) = mode {
            async_fchmodat(path, mode).await?;
        }

        if let Some(size) = size {
            let truncate_len = <libc::off_t as std::convert::TryFrom<u64>>::try_from(size)
                .map_err(|_| Error::Sys(Errno::EINVAL))?;
            async_truncate(path, truncate_len).await?;
        }

        if atime.is_some() || mtime.is_some() {
            let times = [convert_time(atime), convert_time(mtime)];
            let cpath = CString::new(path.as_os_str().as_bytes())?;
            async_utimensat(cpath, times).await?;
        }

        self.get_file_attr(ino, path).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn setattr_by_fd(
        &self,
        ino: u64,
        desc: OpenDescriptor,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        already_injected: bool,
    ) -> Result<Attr> {
        let (fd, path) = self
            .resolve_descriptor_filter_path(ino, desc.generation, desc.fd, desc.original_path)
            .await?;
        if !already_injected {
            inject!(self, SETATTR, &path);
        }

        let truncate_len = size
            .map(|len| {
                <libc::off_t as std::convert::TryFrom<u64>>::try_from(len)
                    .map_err(|_| Error::Sys(Errno::EINVAL))
            })
            .transpose()?;
        let times = (atime.is_some() || mtime.is_some())
            .then(|| [convert_time(atime), convert_time(mtime)]);

        let raw_stat = spawn_blocking(move || -> Result<stat::FileStat> {
            if uid.is_some() || gid.is_some() {
                fchown(fd.as_fd(), uid.map(Uid::from_raw), gid.map(Gid::from_raw))?;
            }
            if let Some(mode) = mode {
                stat::fchmod(fd.as_fd(), stat::Mode::from_bits_truncate(mode))?;
            }
            if let Some(len) = truncate_len {
                ftruncate(fd.as_fd(), len)?;
            }
            if let Some(times) = times {
                let ret = unsafe { libc::futimens(fd.as_raw_fd(), times.as_ptr()) };
                if ret != 0 {
                    return Err(Error::last());
                }
            }
            Ok(stat::fstat(fd.as_fd())?)
        })
        .await??;

        let mut stat = convert_libc_stat_to_fuse_stat(raw_stat)?;
        if ino != FUSE_ROOT_ID {
            stat.ino = INodeNo(ino);
        }
        trace!("before inject attr {:?}", &stat);
        inject_attr!(self, stat, &path);
        trace!("after inject attr {:?}", &stat);
        trace!("return with {:?}", stat);

        let mut reply = Attr::new(stat);
        inject_reply!(self, GETATTR, &path, reply, Attr);

        Ok(reply)
    }
}

#[async_trait]
impl AsyncFileSystemImpl for HookFs {
    fn init(&self) -> Result<()> {
        trace!("init");

        stat::umask(stat::Mode::from_bits_truncate(0));

        Ok(())
    }

    fn destroy(&self) {
        trace!("destroy");
    }

    #[instrument(skip(self))]
    async fn lookup(&self, parent: u64, name: OsString) -> Result<Entry> {
        trace!("lookup");
        inject_with_parent_and_name!(self, LOOKUP, parent, &name);

        let _path_guard = self.path_op_lock.read().await;
        let path = {
            let inode_map = self.inode_map.read().await;
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(name)
        };
        trace!("lookup in {}", path.display());

        let (mut stat, meta) = self.inspect_entry_path(&path).await?;
        let overridden_ino = (stat.ino.0 != meta.backing_ino).then_some(stat.ino.0);

        let (fuse_ino, generation) =
            self.inode_map
                .write()
                .await
                .register_entry(EntryRegistration {
                    overridden_ino,
                    backing_dev: meta.backing_dev,
                    backing_ino: meta.backing_ino,
                    kind: stat.kind,
                    path: path.clone(),
                    identity: meta.identity,
                    exclusive_create: false,
                    already_unlinked: false,
                });
        drop(_path_guard);
        stat.ino = INodeNo(fuse_ino);
        trace!(
            "insert ({}, {}) into inode_map, generation: {}",
            fuse_ino,
            path.display(),
            generation
        );

        let mut reply = Entry::new(stat, generation);
        inject_reply!(self, LOOKUP, path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn forget(&self, ino: u64, nlookup: u64) {
        trace!("forget");
        self.inode_map.write().await.decrease_ref(ino, nlookup)
    }

    #[instrument(skip(self))]
    async fn getattr(&self, ino: u64, fh: Option<u64>) -> Result<Attr> {
        trace!("getattr");

        let current_gen = self.inode_map.read().await.get_generation(ino);
        let (stat, path) = if let Some(desc) = self
            .lookup_open_descriptor(ino, fh, current_gen, false)
            .await
        {
            let (fd, path) = self
                .resolve_descriptor_filter_path(ino, desc.generation, desc.fd, desc.original_path)
                .await?;
            inject!(self, GETATTR, &path);
            let stat = spawn_blocking(move || stat::fstat(fd.as_fd())).await??;
            let mut stat = convert_libc_stat_to_fuse_stat(stat)?;
            if ino != FUSE_ROOT_ID {
                stat.ino = INodeNo(ino);
            }
            inject_attr!(self, stat, &path);
            (stat, path)
        } else {
            inject_with_ino!(self, GETATTR, ino);
            let _path_guard = self.path_op_lock.read().await;
            let target = self.inode_map.read().await.get_open_target(ino)?;
            trace!("getting attr from inode {}", ino);
            let (raw_stat, path) = Self::lstat_live_target(target).await?;
            drop(_path_guard);
            let mut stat = convert_libc_stat_to_fuse_stat(raw_stat)?;
            if ino != FUSE_ROOT_ID {
                stat.ino = INodeNo(ino);
            }
            trace!("before inject attr {:?}", &stat);
            inject_attr!(self, stat, &path);
            trace!("after inject attr {:?}", &stat);
            (stat, path)
        };

        trace!("return with {:?}", stat);

        let mut reply = Attr::new(stat);
        inject_reply!(self, GETATTR, &path, reply, Attr);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn setattr(
        &self,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        fh: Option<u64>,
        _crtime: Option<std::time::SystemTime>,
        _chgtime: Option<std::time::SystemTime>,
        _bkuptime: Option<std::time::SystemTime>,
        _flags: Option<u32>,
    ) -> Result<Attr> {
        trace!("setattr");

        if let Some(fh) = fh {
            if let Some(desc) = self.lookup_open_descriptor_by_fh(ino, fh).await {
                return self
                    .setattr_by_fd(ino, desc, mode, uid, gid, size, atime, mtime, false)
                    .await;
            }
        }

        let maybe_path = self
            .inode_map
            .read()
            .await
            .get_path(ino)
            .ok()
            .map(Path::to_owned);
        let injected = if let Some(path) = maybe_path {
            inject!(self, SETATTR, &path);
            true
        } else {
            false
        };

        let _path_guard = self.path_op_lock.read().await;
        let path = match self.resolve_live_path(ino).await {
            Ok(path) => path,
            Err(Error::InodeNotFound { .. }) | Err(Error::Sys(Errno::ENOENT)) => {
                drop(_path_guard);
                let current_gen = self.inode_map.read().await.get_generation(ino);
                if let Some(desc) = self
                    .lookup_open_descriptor_by_ino(ino, current_gen, size.is_some())
                    .await
                {
                    return self
                        .setattr_by_fd(ino, desc, mode, uid, gid, size, atime, mtime, injected)
                        .await;
                }
                return Err(Error::InodeNotFound { inode: ino });
            }
            Err(err) => return Err(err),
        };

        let stat = match self
            .setattr_by_path(ino, &path, mode, uid, gid, size, atime, mtime)
            .await
        {
            Ok(stat) => stat,
            Err(Error::Sys(Errno::ENOENT)) => {
                drop(_path_guard);
                let current_gen = self.inode_map.read().await.get_generation(ino);
                if let Some(desc) = self
                    .lookup_open_descriptor_by_ino(ino, current_gen, size.is_some())
                    .await
                {
                    return self
                        .setattr_by_fd(ino, desc, mode, uid, gid, size, atime, mtime, injected)
                        .await;
                }
                return Err(Error::Sys(Errno::ENOENT));
            }
            Err(err) => return Err(err),
        };
        drop(_path_guard);
        trace!("return with {:?}", stat);
        let mut reply = Attr::new(stat);
        inject_reply!(self, GETATTR, &path, reply, Attr);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn readlink(&self, ino: u64) -> Result<Data> {
        trace!("readlink");

        inject_with_ino!(self, READLINK, ino);
        let _path_guard = self.path_op_lock.read().await;
        let link_path = self.resolve_live_path(ino).await?;

        let path = async_readlink(&link_path).await?;
        drop(_path_guard);

        let path = CString::new(path.as_os_str().as_bytes())?;

        let data = path.as_bytes_with_nul();
        trace!("reply with data: {:?}", data);

        let mut reply = Data::new(path.into_bytes());
        inject_reply!(self, READLINK, &link_path, reply, Data);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn mknod(
        &self,
        parent: u64,
        name: OsString,
        mode: u32,
        _umask: u32,
        rdev: u32,
        uid: u32,
        gid: u32,
    ) -> Result<Entry> {
        trace!("mknod");
        inject_with_parent_and_name!(self, MKNOD, parent, &name);

        let path = {
            let inode_map = self.inode_map.read().await;
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(&name)
        };
        inject!(self, MKNOD, path.as_path());
        let _path_guard = self.path_op_lock.read().await;
        let path = {
            let inode_map = self.inode_map.read().await;
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(&name)
        };
        let cpath = CString::new(path.as_os_str().as_bytes())?;

        trace!("mknod for {:?}", cpath);

        async_mknod(cpath, mode, rdev as u64).await?;
        async_lchown(&path, Some(uid), Some(gid)).await?;

        let (mut stat, meta) = self.inspect_entry_path(&path).await?;
        let overridden_ino = (stat.ino.0 != meta.backing_ino).then_some(stat.ino.0);
        let (fuse_ino, generation) =
            self.inode_map
                .write()
                .await
                .register_entry(EntryRegistration {
                    overridden_ino,
                    backing_dev: meta.backing_dev,
                    backing_ino: meta.backing_ino,
                    kind: stat.kind,
                    path: path.clone(),
                    identity: meta.identity,
                    exclusive_create: true,
                    already_unlinked: false,
                });
        drop(_path_guard);
        stat.ino = INodeNo(fuse_ino);
        let mut reply = Entry::new(stat, generation);
        inject_reply!(self, LOOKUP, path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn mkdir(
        &self,
        parent: u64,
        name: OsString,
        mode: u32,
        _umask: u32,
        uid: u32,
        gid: u32,
    ) -> Result<Entry> {
        trace!("mkdir");
        inject_with_parent_and_name!(self, MKDIR, parent, &name);

        let _path_guard = self.path_op_lock.read().await;
        let path = {
            let inode_map = self.inode_map.read().await;
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(&name)
        };

        let mode = stat::Mode::from_bits_truncate(mode);
        trace!("create directory with mode: {:?}", mode);
        async_mkdir(&path, mode).await?;
        trace!("setting owner {}:{}", uid, gid);
        async_lchown(&path, Some(uid), Some(gid)).await?;

        let (mut stat, meta) = self.inspect_entry_path(&path).await?;
        let overridden_ino = (stat.ino.0 != meta.backing_ino).then_some(stat.ino.0);
        let (fuse_ino, generation) =
            self.inode_map
                .write()
                .await
                .register_entry(EntryRegistration {
                    overridden_ino,
                    backing_dev: meta.backing_dev,
                    backing_ino: meta.backing_ino,
                    kind: stat.kind,
                    path: path.clone(),
                    identity: meta.identity,
                    exclusive_create: true,
                    already_unlinked: false,
                });
        drop(_path_guard);
        stat.ino = INodeNo(fuse_ino);
        let mut reply = Entry::new(stat, generation);
        inject_reply!(self, LOOKUP, path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn unlink(&self, parent: u64, name: OsString) -> Result<()> {
        trace!("unlink");
        inject_with_parent_and_name!(self, UNLINK, parent, &name);

        let _path_guard = self.path_op_lock.write().await;

        let path = {
            let inode_map = self.inode_map.read().await;
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(name)
        };

        let raw_stat = async_stat(&path).await?;
        let last_link = raw_stat.st_nlink <= 1;
        let mut stat = convert_libc_stat_to_fuse_stat(raw_stat)?;
        let raw_ino = stat.ino.0;
        inject_attr!(self, stat, &path);
        let overridden_ino = (stat.ino.0 != raw_ino).then_some(stat.ino.0);

        trace!("unlinking {}", path.display());
        async_unlink(&path).await?;

        let mut inode_map = self.inode_map.write().await;
        if let Some(target_ino) =
            inode_map.resolve_existing_fuse_ino(raw_stat.st_dev, raw_stat.st_ino, overridden_ino)
        {
            trace!("remove {:x} from inode_map", target_ino);
            inode_map.mark_path_removed(target_ino, &path, last_link);
        } else if last_link && self.prober.may_use_fallback(raw_stat.st_dev) {
            inode_map.retire_fallback_generation(raw_stat.st_dev, raw_stat.st_ino, None);
        }

        Ok(())
    }

    #[instrument(skip(self))]
    async fn rmdir(&self, parent: u64, name: OsString) -> Result<()> {
        trace!("rmdir");
        inject_with_parent_and_name!(self, RMDIR, parent, &name);

        let _path_guard = self.path_op_lock.write().await;

        let path = {
            let inode_map = self.inode_map.read().await;
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(name)
        };

        let raw_stat = async_stat(&path).await?;
        let mut stat = convert_libc_stat_to_fuse_stat(raw_stat)?;
        let raw_ino = stat.ino.0;
        inject_attr!(self, stat, &path);
        let overridden_ino = (stat.ino.0 != raw_ino).then_some(stat.ino.0);

        let cpath = CString::new(path.as_os_str().as_bytes())?;
        async_rmdir(cpath).await?;

        let mut inode_map = self.inode_map.write().await;
        if let Some(target_ino) =
            inode_map.resolve_existing_fuse_ino(raw_stat.st_dev, raw_stat.st_ino, overridden_ino)
        {
            trace!("remove {:x} from inode_map", target_ino);
            inode_map.mark_path_removed(target_ino, &path, true);
        } else if self.prober.may_use_fallback(raw_stat.st_dev) {
            inode_map.retire_fallback_generation(raw_stat.st_dev, raw_stat.st_ino, None);
        }

        Ok(())
    }

    #[instrument(skip(self))]
    async fn symlink(
        &self,
        parent: u64,
        name: OsString,
        link: PathBuf,
        uid: u32,
        gid: u32,
    ) -> Result<Entry> {
        trace!("symlink");
        inject_with_parent_and_name!(self, SYMLINK, parent, &name);

        let _path_guard = self.path_op_lock.read().await;
        let path = {
            let inode_map = self.inode_map.read().await;
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(&name)
        };

        trace!("create symlink: {} => {}", path.display(), link.display());

        let path_clone = path.clone();
        spawn_blocking(move || symlinkat(&link, AT_FDCWD, &path_clone)).await??;

        trace!("setting owner {}:{}", uid, gid);
        async_lchown(&path, Some(uid), Some(gid)).await?;

        let (mut stat, meta) = self.inspect_entry_path(&path).await?;
        let overridden_ino = (stat.ino.0 != meta.backing_ino).then_some(stat.ino.0);
        let (fuse_ino, generation) =
            self.inode_map
                .write()
                .await
                .register_entry(EntryRegistration {
                    overridden_ino,
                    backing_dev: meta.backing_dev,
                    backing_ino: meta.backing_ino,
                    kind: stat.kind,
                    path: path.clone(),
                    identity: meta.identity,
                    exclusive_create: true,
                    already_unlinked: false,
                });
        drop(_path_guard);
        stat.ino = INodeNo(fuse_ino);
        let mut reply = Entry::new(stat, generation);
        inject_reply!(self, LOOKUP, path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn rename(
        &self,
        parent: u64,
        name: OsString,
        newparent: u64,
        newname: OsString,
        flags: u32,
    ) -> Result<()> {
        trace!("rename");
        inject_with_parent_and_name!(self, RENAME, parent, &name);

        let _path_guard = self.path_op_lock.write().await;

        let (old_path, new_path) = {
            let inode_map = self.inode_map.read().await;
            let parent_path = inode_map.get_path(parent)?;
            let new_parent_path = inode_map.get_path(newparent)?;
            (parent_path.join(&name), new_parent_path.join(&newname))
        };

        trace!("get original path: {}", old_path.display());
        trace!("get new path: {}", new_path.display());
        trace!(
            "rename from {} to {}",
            old_path.display(),
            new_path.display()
        );

        let flags = RenameFlags::from_bits_retain(flags);
        if flags.contains(RenameFlags::RENAME_EXCHANGE) {
            let new_path_clone = new_path.clone();
            let old_path_clone = old_path.clone();
            spawn_blocking(move || {
                renameat2(AT_FDCWD, &old_path_clone, AT_FDCWD, &new_path_clone, flags)
            })
            .await??;

            trace!(
                "exchange ({} <-> {})",
                old_path.display(),
                new_path.display()
            );
            self.inode_map
                .write()
                .await
                .exchange_paths(&old_path, &new_path);

            return Ok(());
        }

        let replaced = match async_stat(&new_path).await {
            Ok(raw_stat) => {
                let last_link =
                    (raw_stat.st_mode & libc::S_IFMT) == libc::S_IFDIR || raw_stat.st_nlink <= 1;
                let mut attr = convert_libc_stat_to_fuse_stat(raw_stat)?;
                let raw_ino = attr.ino.0;
                inject_attr!(self, attr, &new_path);
                let overridden_ino = (attr.ino.0 != raw_ino).then_some(attr.ino.0);
                Some((raw_stat.st_dev, raw_stat.st_ino, overridden_ino, last_link))
            }
            Err(_) => None,
        };

        let new_path_clone = new_path.clone();
        let old_path_clone = old_path.clone();
        spawn_blocking(move || {
            renameat2(AT_FDCWD, &old_path_clone, AT_FDCWD, &new_path_clone, flags)
        })
        .await??;

        let (mut stat, meta) = self.inspect_entry_path(&new_path).await?;
        let overridden_ino = (stat.ino.0 != meta.backing_ino).then_some(stat.ino.0);
        let mut inode_map = self.inode_map.write().await;
        let moved_ino = inode_map
            .resolve_existing_fuse_ino(meta.backing_dev, meta.backing_ino, overridden_ino)
            .unwrap_or_else(|| {
                inode_map.resolve_or_assign_fuse_ino(
                    meta.backing_dev,
                    meta.backing_ino,
                    overridden_ino,
                )
            });
        let same_file_noop = replaced.as_ref().is_some_and(|(rep_dev, rep_ino, _, _)| {
            (*rep_dev, *rep_ino) == (meta.backing_dev, meta.backing_ino)
        });
        if let Some((rep_dev, rep_ino, rep_override, last_link)) = replaced {
            if let Some(replaced_fuse_ino) =
                inode_map.resolve_existing_fuse_ino(rep_dev, rep_ino, rep_override)
            {
                if replaced_fuse_ino != moved_ino {
                    inode_map.mark_path_removed(replaced_fuse_ino, &new_path, last_link);
                }
            } else if last_link && !same_file_noop && self.prober.may_use_fallback(rep_dev) {
                inode_map.retire_fallback_generation(rep_dev, rep_ino, None);
            }
        }
        if overridden_ino.is_none() {
            stat.ino = INodeNo(moved_ino);
        }
        trace!(
            "rename ({:x}, {} -> {})",
            stat.ino.0,
            old_path.display(),
            new_path.display()
        );
        inode_map.rename_path(
            moved_ino,
            &old_path,
            &new_path,
            meta.backing_dev,
            meta.backing_ino,
            stat.kind,
            meta.identity,
            overridden_ino.is_none(),
            same_file_noop,
        );

        Ok(())
    }

    #[instrument(skip(self))]
    async fn link(&self, ino: u64, newparent: u64, newname: OsString) -> Result<Entry> {
        trace!("link");
        inject_with_ino!(self, LINK, ino);

        let _path_guard = self.path_op_lock.read().await;
        let (target, new_path) = {
            let inode_map = self.inode_map.read().await;
            let target = inode_map.get_open_target(ino)?;
            let new_parent_path = inode_map.get_path(newparent)?;
            (target, new_parent_path.join(&newname))
        };

        let new_path_clone = new_path.clone();
        spawn_blocking(move || -> Result<()> {
            let check_identity = target.paths.len() > 1 && target.backing_ino != 0;
            let mut last_err = None;
            for candidate in target.paths.into_iter().rev() {
                if check_identity {
                    match stat::lstat(&candidate) {
                        Ok(st)
                            if st.st_dev == target.backing_dev
                                && st.st_ino == target.backing_ino => {}
                        Ok(_) | Err(Errno::ENOENT) => {
                            last_err = Some(Error::Sys(Errno::ENOENT));
                            continue;
                        }
                        Err(err) => return Err(Error::Sys(err)),
                    }
                }
                trace!(
                    "link from {} to {}",
                    new_path_clone.display(),
                    candidate.display()
                );
                match linkat(
                    AT_FDCWD,
                    &candidate,
                    AT_FDCWD,
                    &new_path_clone,
                    AtFlags::empty(),
                ) {
                    Ok(()) => return Ok(()),
                    Err(Errno::ENOENT) => {
                        last_err = Some(Error::Sys(Errno::ENOENT));
                    }
                    Err(err) => return Err(Error::Sys(err)),
                }
            }
            Err(last_err.unwrap_or(Error::Sys(Errno::ENOENT)))
        })
        .await??;

        let (mut stat, meta) = self.inspect_entry_path(&new_path).await?;
        let overridden_ino = (stat.ino.0 != meta.backing_ino).then_some(stat.ino.0);
        let (fuse_ino, generation) =
            self.inode_map
                .write()
                .await
                .register_entry(EntryRegistration {
                    overridden_ino,
                    backing_dev: meta.backing_dev,
                    backing_ino: meta.backing_ino,
                    kind: stat.kind,
                    path: new_path.clone(),
                    identity: meta.identity,
                    exclusive_create: false,
                    already_unlinked: false,
                });
        drop(_path_guard);
        stat.ino = INodeNo(fuse_ino);
        let mut reply = Entry::new(stat, generation);
        inject_reply!(self, LOOKUP, new_path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn open(&self, ino: u64, flags: i32) -> Result<Open> {
        trace!("open");
        inject_with_ino!(self, OPEN, ino);

        // TODO: support direct io
        if flags & libc::O_DIRECT != 0 {
            debug!("direct io flag is ignored directly")
        }
        // filter out append. The kernel layer will translate the
        // offsets for us appropriately.
        let filtered_flags = flags & (!libc::O_APPEND) & (!libc::O_DIRECT);
        let filtered_flags = OFlag::from_bits_truncate(filtered_flags);

        let path_guard = self.path_op_lock.read().await;
        let target = self.inode_map.read().await.get_open_target(ino)?;

        // Never hold path_op_lock across a potentially blocking FIFO/device open.
        let path_guard = if target.kind != FileType::RegularFile && (flags & libc::O_NONBLOCK) == 0
        {
            drop(path_guard);
            None
        } else {
            Some(path_guard)
        };

        trace!("open with flags: {:?}", filtered_flags);

        let paths = target.paths;
        let backing_dev = target.backing_dev;
        let backing_ino = target.backing_ino;
        let (fd, path) = spawn_blocking(move || -> Result<(OwnedFd, PathBuf)> {
            let check_identity = paths.len() > 1 && backing_ino != 0;
            let mut last_err = None;
            for candidate in paths.into_iter().rev() {
                if check_identity {
                    match stat::lstat(&candidate) {
                        Ok(st) if st.st_dev == backing_dev && st.st_ino == backing_ino => {}
                        Ok(_) | Err(Errno::ENOENT) => {
                            last_err = Some(Error::Sys(Errno::ENOENT));
                            continue;
                        }
                        Err(err) => return Err(Error::Sys(err)),
                    }
                }
                match open(&candidate, filtered_flags, stat::Mode::S_IRWXU) {
                    Ok(fd) => {
                        if check_identity {
                            let fd_stat = stat::fstat(&fd)?;
                            if fd_stat.st_dev != backing_dev || fd_stat.st_ino != backing_ino {
                                last_err = Some(Error::Sys(Errno::ENOENT));
                                continue;
                            }
                        }
                        return Ok((fd, candidate));
                    }
                    Err(Errno::ENOENT) => {
                        last_err = Some(Error::Sys(Errno::ENOENT));
                    }
                    Err(err) => return Err(Error::Sys(err)),
                }
            }
            Err(last_err.unwrap_or(Error::Sys(Errno::ENOENT)))
        })
        .await??;
        drop(path_guard);

        let fh = self.opened_files.write().await.insert(File::new(
            fd,
            ino,
            target.generation,
            is_writable_open_flags(flags),
            &path,
        )) as u64;

        trace!("return with fh: {}, flags: {}", fh, 0);

        let mut reply = Open::new(fh, FopenFlags::empty());
        inject_reply!(self, OPEN, &path, reply, Open);
        // TODO: force DIRECT_IO is not a great option
        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn read(
        &self,
        _ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
    ) -> Result<Data> {
        trace!("read");
        inject_with_fh!(self, READ, fh);

        let opened_files = self.opened_files.read().await;
        let file = opened_files.get(fh as usize)?;
        let buf = async_read(file.fd, size as usize, offset).await?;

        let mut reply = Data::new(buf);
        inject_reply!(self, READ, &file.original_path(), reply, Data);
        Ok(reply)
    }

    #[instrument(skip(self, data))]
    async fn write(
        &self,
        _ino: u64,
        fh: u64,
        offset: i64,
        mut data: Vec<u8>,
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
    ) -> Result<Write> {
        trace!("write");
        inject_with_fh!(self, WRITE, fh);
        inject_write_data!(self, fh, data);
        let opened_files = self.opened_files.read().await;
        let file = opened_files.get(fh as usize)?;

        let size = async_write(file.fd, data, offset).await?;
        let mut reply = Write::new(size as u32);
        inject_reply!(self, WRITE, file.original_path(), reply, Write);
        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn flush(&self, _ino: u64, fh: u64, _lock_owner: u64) -> Result<()> {
        trace!("flush");
        inject_with_fh!(self, FLUSH, fh);

        // flush is implemented with fsync. Is it the correct way?
        let opened_files = self.opened_files.read().await;
        let fd: RawFd = {
            let file = opened_files.get(fh as usize)?;
            file.fd
        };
        spawn_blocking(move || {
            // The opened_files read guard prevents release from closing this descriptor.
            fsync(unsafe { BorrowedFd::borrow_raw(fd) })
        })
        .await??;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn release(
        &self,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
    ) -> Result<()> {
        trace!("release");

        let file = self.opened_files.write().await.try_remove(fh as usize);
        if let Some(file) = file {
            match Arc::try_unwrap(file.owned_fd) {
                Ok(owned_fd) => async_close(owned_fd.into_raw_fd()).await?,
                Err(shared_fd) => {
                    spawn_blocking(move || drop(shared_fd)).await?;
                }
            }
        }
        Ok(())
    }

    #[instrument(skip(self))]
    async fn fsync(&self, _ino: u64, fh: u64, _datasync: bool) -> Result<()> {
        trace!("fsync");
        inject_with_fh!(self, FSYNC, fh);

        let opened_files = self.opened_files.read().await;
        let fd: RawFd = {
            let file = opened_files.get(fh as usize)?;
            file.fd
        };

        spawn_blocking(move || {
            // The opened_files read guard prevents release from closing this descriptor.
            fsync(unsafe { BorrowedFd::borrow_raw(fd) })
        })
        .await??;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn opendir(&self, ino: u64, flags: i32) -> Result<Open> {
        trace!("opendir");
        inject_with_ino!(self, OPENDIR, ino);

        let _path_guard = self.path_op_lock.read().await;
        let (path, generation) = {
            let inode_map = self.inode_map.read().await;
            let path = inode_map.get_path(ino)?.to_owned();
            let generation = inode_map.get_generation(ino).unwrap_or(0);
            (path, generation)
        };
        let filtered_flags = flags & (!libc::O_APPEND);
        let filtered_flags = OFlag::from_bits_truncate(filtered_flags);

        let path_clone = path.clone();
        let (dir, backing_dev, parent_backing) = spawn_blocking(move || -> Result<_> {
            trace!("opening directory {}", path_clone.display());
            let dir = dir::Dir::open(&path_clone, filtered_flags, stat::Mode::S_IRWXU)?;
            let backing_dev = stat::fstat(&dir)?.st_dev;
            let parent_backing = if ino == FUSE_ROOT_ID {
                None
            } else {
                stat::fstatat(&dir, "..", AtFlags::AT_SYMLINK_NOFOLLOW)
                    .ok()
                    .map(|st| (st.st_dev, st.st_ino))
            };
            Ok((dir, backing_dev, parent_backing))
        })
        .await??;
        drop(_path_guard);
        trace!("directory {} opened", path.display());
        let fh = self.opened_dirs.write().await.insert(Dir::new(
            dir,
            ino,
            generation,
            backing_dev,
            parent_backing,
            &path,
        )) as u64;
        trace!("return with fh: {}, flags: {}", fh, flags);

        let mut reply = Open::new(fh, FopenFlags::empty());
        inject_reply!(self, OPENDIR, &path, reply, Open);
        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn readdir(
        &self,
        ino: u64,
        fh: u64,
        offset: i64,
        reply: &mut ReplyDirectory,
    ) -> Result<()> {
        trace!("readdir");
        inject_with_dir_fh!(self, READDIR, fh);

        const READDIR_STAT_BATCH: usize = 128;

        let offset = offset as usize;
        let (dir_fd, dir_backing_dev, dir_parent_backing, mut entries) = {
            let opened_dirs = self.opened_dirs.read().await;
            let dir = opened_dirs.get(fh as usize)?;
            let backing_dev = dir.backing_dev;
            let parent_backing = dir.parent_backing;
            let mut dir_guard = dir.dir.dir.lock().unwrap_or_else(|e| e.into_inner());
            // TODO: optimize the implementation
            let all_entries: Vec<_> = dir_guard.iter().collect();
            if offset >= all_entries.len() {
                trace!("empty reply");
                return Ok(());
            }
            let dir_fd = dir.clone_fd();
            let mut entries = Vec::with_capacity(all_entries.len() - offset);
            for (index, entry) in all_entries.into_iter().enumerate().skip(offset) {
                let entry = entry?;
                let name = OsStr::from_bytes(entry.file_name().to_bytes()).to_owned();
                let file_type = convert_filetype(entry.file_type().ok_or(Error::UnknownFileType)?);
                entries.push((entry.ino(), (index + 1) as u64, file_type, name));
            }
            (dir_fd, backing_dev, parent_backing, entries)
        };

        let mut drained = entries.drain(..);
        'batches: loop {
            let batch: Vec<_> = drained.by_ref().take(READDIR_STAT_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            let dir_fd_clone = dir_fd.clone();
            let batch = spawn_blocking(move || {
                batch
                    .into_iter()
                    .map(|(entry_ino, next_offset, file_type, name)| {
                        let (entry_dev, resolved_backing_ino) =
                            if name == OsStr::new(".") || name == OsStr::new("..") {
                                (dir_backing_dev, entry_ino)
                            } else {
                                stat::fstatat(
                                    dir_fd_clone.as_fd(),
                                    name.as_os_str(),
                                    AtFlags::AT_SYMLINK_NOFOLLOW,
                                )
                                .ok()
                                .map(|st| (st.st_dev, st.st_ino))
                                .unwrap_or((dir_backing_dev, entry_ino))
                            };
                        (
                            entry_dev,
                            resolved_backing_ino,
                            next_offset,
                            file_type,
                            name,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .await?;

            let resolved_inos: Vec<u64> = {
                let inode_map = self.inode_map.read().await;
                batch
                    .iter()
                    .map(|(entry_dev, entry_ino, _, _, name)| {
                        if name == OsStr::new(".") {
                            if ino == FUSE_ROOT_ID {
                                *entry_ino
                            } else {
                                ino
                            }
                        } else if name == OsStr::new("..") {
                            if ino == FUSE_ROOT_ID {
                                *entry_ino
                            } else if let Some((parent_dev, parent_ino)) = dir_parent_backing {
                                inode_map.resolve_readdir_ino(parent_dev, parent_ino)
                            } else {
                                *entry_ino
                            }
                        } else {
                            inode_map.resolve_readdir_ino(*entry_dev, *entry_ino)
                        }
                    })
                    .collect()
            };

            for ((_, _, next_offset, file_type, name), fuse_ino) in
                batch.into_iter().zip(resolved_inos)
            {
                if !reply.add(INodeNo(fuse_ino), next_offset, file_type, &name) {
                    trace!("add file {:?}", name);
                } else {
                    trace!("buffer is full");
                    break 'batches;
                }
            }
        }

        trace!("iterated all files");
        Ok(())
    }

    #[instrument(skip(self))]
    async fn releasedir(&self, _ino: u64, fh: u64, _flags: i32) -> Result<()> {
        trace!("releasedir");

        let dir = self.opened_dirs.write().await.try_remove(fh as usize);
        if let Some(dir) = dir {
            spawn_blocking(move || drop(dir)).await?;
        }
        Ok(())
    }

    #[instrument(skip(self))]
    async fn fsyncdir(&self, ino: u64, fh: u64, _datasync: bool) -> Result<()> {
        trace!("fsyncdir");
        let (fd, dir_generation, original_path) = {
            let opened_dirs = self.opened_dirs.read().await;
            let dir = opened_dirs.get(fh as usize)?;
            (
                dir.clone_fd(),
                dir.generation,
                dir.original_path().to_owned(),
            )
        };
        let (fd, path) = self
            .resolve_descriptor_filter_path(ino, dir_generation, fd, original_path)
            .await?;
        inject!(self, FSYNCDIR, &path);

        spawn_blocking(move || fsync(fd.as_fd())).await??;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn statfs(&self, ino: u64) -> Result<StatFs> {
        trace!("statfs");
        let path = self.lookup_statfs_path(ino).await;
        inject!(self, STATFS, &path);

        let origin_path = self.original_path.clone();
        let stat = spawn_blocking(move || statfs::statfs(&origin_path)).await??;

        let mut reply = StatFs::new(
            stat.blocks(),
            stat.blocks_free(),
            stat.blocks_available(),
            stat.files(),
            stat.files_free(),
            stat.block_size() as u32,
            stat.maximum_name_length() as u32,
            stat.block_size() as u32,
        );
        inject_reply!(self, STATFS, &path, reply, StatFs);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn setxattr(
        &self,
        ino: u64,
        name: OsString,
        value: Vec<u8>,
        flags: i32,
        _position: u32,
    ) -> Result<()> {
        trace!("setxattr");
        let target = self.resolve_xattr_target(ino, &Method::SETXATTR).await?;
        let name = Arc::new(CString::new(name.as_bytes())?);
        let value: Arc<[u8]> = value.into();

        match target {
            XattrTarget::Path { path, _guard } => {
                let cpath = CString::new(path.as_os_str().as_bytes())?;
                match async_setxattr(cpath, name.clone(), value.clone(), flags).await {
                    Ok(()) => {
                        drop(_guard);
                    }
                    Err(Error::Sys(Errno::ENOENT)) => {
                        drop(_guard);
                        let current_gen = self.inode_map.read().await.get_generation(ino);
                        if let Some(desc) = self
                            .lookup_open_descriptor_by_ino(ino, current_gen, false)
                            .await
                        {
                            async_fsetxattr(desc.fd, name, value, flags).await?;
                        } else {
                            return Err(Error::Sys(Errno::ENOENT));
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            XattrTarget::Fd { fd, path: _ } => {
                async_fsetxattr(fd, name, value, flags).await?;
            }
        }

        Ok(())
    }

    #[instrument(skip(self))]
    async fn getxattr(&self, ino: u64, name: OsString, size: u32) -> Result<Xattr> {
        trace!("getxattr");
        let target = self.resolve_xattr_target(ino, &Method::GETXATTR).await?;
        let name = Arc::new(CString::new(name.as_bytes())?);

        let (path, mut reply) = match target {
            XattrTarget::Path { path, _guard } => {
                let cpath = CString::new(path.as_os_str().as_bytes())?;
                match async_getxattr(cpath, name.clone(), size as usize).await {
                    Ok(reply) => {
                        drop(_guard);
                        (path, reply)
                    }
                    Err(Error::Sys(Errno::ENOENT)) => {
                        drop(_guard);
                        let current_gen = self.inode_map.read().await.get_generation(ino);
                        if let Some(desc) = self
                            .lookup_open_descriptor_by_ino(ino, current_gen, false)
                            .await
                        {
                            let reply = async_fgetxattr(desc.fd, name, size as usize).await?;
                            (desc.original_path, reply)
                        } else {
                            return Err(Error::Sys(Errno::ENOENT));
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            XattrTarget::Fd { fd, path } => {
                let reply = async_fgetxattr(fd, name, size as usize).await?;
                (path, reply)
            }
        };

        trace!("return with {:?}", reply);
        inject_reply!(self, GETXATTR, &path, reply, Xattr);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn listxattr(&self, ino: u64, size: u32) -> Result<Xattr> {
        trace!("listxattr");
        let target = self.resolve_xattr_target(ino, &Method::LISTXATTR).await?;

        let (path, mut reply) = match target {
            XattrTarget::Path { path, _guard } => {
                let cpath = CString::new(path.as_os_str().as_bytes())?;
                match async_listxattr(cpath, size as usize).await {
                    Ok(reply) => {
                        drop(_guard);
                        (path, reply)
                    }
                    Err(Error::Sys(Errno::ENOENT)) => {
                        drop(_guard);
                        let current_gen = self.inode_map.read().await.get_generation(ino);
                        if let Some(desc) = self
                            .lookup_open_descriptor_by_ino(ino, current_gen, false)
                            .await
                        {
                            let reply = async_flistxattr(desc.fd, size as usize).await?;
                            (desc.original_path, reply)
                        } else {
                            return Err(Error::Sys(Errno::ENOENT));
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            XattrTarget::Fd { fd, path } => {
                let reply = async_flistxattr(fd, size as usize).await?;
                (path, reply)
            }
        };

        inject_reply!(self, LISTXATTR, &path, reply, Xattr);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn removexattr(&self, ino: u64, name: OsString) -> Result<()> {
        trace!("removexattr");
        let target = self.resolve_xattr_target(ino, &Method::REMOVEXATTR).await?;
        let name = Arc::new(CString::new(name.as_bytes())?);

        match target {
            XattrTarget::Path { path, _guard } => {
                let cpath = CString::new(path.as_os_str().as_bytes())?;
                match async_removexattr(cpath, name.clone()).await {
                    Ok(()) => {
                        drop(_guard);
                    }
                    Err(Error::Sys(Errno::ENOENT)) => {
                        drop(_guard);
                        let current_gen = self.inode_map.read().await.get_generation(ino);
                        if let Some(desc) = self
                            .lookup_open_descriptor_by_ino(ino, current_gen, false)
                            .await
                        {
                            async_fremovexattr(desc.fd, name).await?;
                        } else {
                            return Err(Error::Sys(Errno::ENOENT));
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            XattrTarget::Fd { fd, path: _ } => {
                async_fremovexattr(fd, name).await?;
            }
        }
        Ok(())
    }

    #[instrument(skip(self))]
    async fn access(&self, ino: u64, mask: i32) -> Result<()> {
        trace!("access");
        inject_with_ino!(self, ACCESS, ino);

        let _path_guard = self.path_op_lock.read().await;
        let path = self.resolve_live_path(ino).await?;
        let mask = AccessFlags::from_bits_truncate(mask);

        spawn_blocking(move || nix::unistd::access(&path, mask)).await??;
        drop(_path_guard);

        Ok(())
    }

    #[instrument(skip(self))]
    async fn create(
        &self,
        parent: u64,
        name: OsString,
        mode: u32,
        _umask: u32,
        flags: i32,
        uid: u32,
        gid: u32,
    ) -> Result<Create> {
        trace!("create");
        inject_with_parent_and_name!(self, CREATE, parent, &name);

        let filtered_flags = flags & (!libc::O_APPEND);
        let filtered_flags = OFlag::from_bits_truncate(filtered_flags);
        let mode = stat::Mode::from_bits_truncate(mode);

        let nonblocking_open = (flags & (libc::O_EXCL | libc::O_NONBLOCK)) != 0;
        let mut path_guard = if nonblocking_open {
            Some(self.path_op_lock.read().await)
        } else {
            None
        };
        let path = {
            let inode_map = self.inode_map.read().await;
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(name)
        };

        trace!("create with flags: {:?}, mode: {:?}", filtered_flags, mode);
        let fd = async_open_owned(&path, filtered_flags, mode).await?;
        if path_guard.is_none() {
            path_guard = Some(self.path_op_lock.read().await);
        }
        trace!("setting owner {}:{} for file", uid, gid);
        let fd = spawn_blocking(move || -> Result<OwnedFd> {
            fchown(&fd, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))?;
            Ok(fd)
        })
        .await??;

        let (fd, mut stat, meta) = self.inspect_entry_fd(fd, &path).await?;
        let overridden_ino = (stat.ino.0 != meta.backing_ino).then_some(stat.ino.0);
        let (fuse_ino, generation) =
            self.inode_map
                .write()
                .await
                .register_entry(EntryRegistration {
                    overridden_ino,
                    backing_dev: meta.backing_dev,
                    backing_ino: meta.backing_ino,
                    kind: stat.kind,
                    path: path.clone(),
                    identity: meta.identity,
                    exclusive_create: (flags & libc::O_EXCL) != 0,
                    already_unlinked: meta.raw_nlink == 0,
                });
        drop(path_guard);
        stat.ino = INodeNo(fuse_ino);
        let fh = self.opened_files.write().await.insert(File::new(
            fd,
            fuse_ino,
            generation,
            is_writable_open_flags(flags),
            &path,
        ));

        trace!(
            "return with stat: {:?}, generation: {}, fh: {}",
            stat,
            generation,
            fh
        );
        let mut reply = Create::new(stat, generation, fh as u64, FopenFlags::empty());
        inject_reply!(self, CREATE, path.as_path(), reply, Create);
        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn getlk(
        &self,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
    ) -> Result<Lock> {
        trace!("getlk");
        // kernel will implement for hookfs
        Err(Error::Sys(Errno::ENOSYS))
    }

    #[instrument(skip(self))]
    async fn setlk(
        &self,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        _sleep: bool,
    ) -> Result<()> {
        trace!("setlk");
        Err(Error::Sys(Errno::ENOSYS))
    }

    #[instrument(skip(self))]
    async fn bmap(&self, _ino: u64, _blocksize: u32, _idx: u64, reply: ReplyBmap) {
        error!("unimplemented");
        reply.error(fuser::Errno::ENOSYS);
    }

    #[instrument(skip(self, in_data))]
    async fn ioctl(
        &self,
        _ino: u64,
        fh: u64,
        flags: IoctlFlags,
        cmd: u32,
        in_data: Vec<u8>,
        out_size: u32,
    ) -> Result<Ioctl> {
        trace!("ioctl");
        let (buf_len, reply_len) = validate_ioctl(flags, cmd, in_data.len(), out_size)?;
        let (fd, path) = if flags.contains(IoctlFlags::FUSE_IOCTL_DIR) {
            let opened_dirs = self.opened_dirs.read().await;
            let dir = opened_dirs.get(fh as usize)?;
            let path = dir.original_path().to_owned();
            (dir.clone_fd(), path)
        } else {
            let opened_files = self.opened_files.read().await;
            let file = opened_files.get(fh as usize)?;
            let path = file.original_path().to_owned();
            (file.clone_fd(), path)
        };
        inject!(self, IOCTL, &path);

        let (ret, out_data) = async_ioctl(fd, cmd, in_data, reply_len, buf_len).await?;

        let mut reply = Ioctl::new(ret, out_data);
        inject_reply!(self, IOCTL, &path, reply, Ioctl);
        Ok(reply)
    }
}

async fn async_setxattr(
    path: CString,
    name: Arc<CString>,
    data: Arc<[u8]>,
    flags: i32,
) -> Result<()> {
    spawn_blocking(move || {
        let data_ptr = if data.is_empty() {
            std::ptr::null()
        } else {
            data.as_ptr() as *const libc::c_void
        };
        let ret = unsafe { lsetxattr(path.as_ptr(), name.as_ptr(), data_ptr, data.len(), flags) };

        if ret == -1 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await?
}

async fn async_fsetxattr(
    fd: SharedFd,
    name: Arc<CString>,
    data: Arc<[u8]>,
    flags: i32,
) -> Result<()> {
    spawn_blocking(move || {
        let data_ptr = if data.is_empty() {
            std::ptr::null()
        } else {
            data.as_ptr() as *const libc::c_void
        };
        let ret = unsafe { fsetxattr(fd.as_raw_fd(), name.as_ptr(), data_ptr, data.len(), flags) };

        if ret == -1 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await?
}

async fn async_getxattr(path: CString, name: Arc<CString>, size: usize) -> Result<Xattr> {
    spawn_blocking(move || {
        if size == 0 {
            let ret = unsafe { lgetxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
            if ret == -1 {
                Err(Error::last())
            } else {
                Ok(Xattr::size(ret as u32))
            }
        } else {
            let mut buf = vec![0u8; size];
            let ret = unsafe {
                lgetxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    size,
                )
            };
            if ret == -1 {
                Err(Error::last())
            } else {
                buf.truncate(ret as usize);
                Ok(Xattr::data(buf))
            }
        }
    })
    .await?
}

async fn async_fgetxattr(fd: SharedFd, name: Arc<CString>, size: usize) -> Result<Xattr> {
    spawn_blocking(move || {
        if size == 0 {
            let ret = unsafe { fgetxattr(fd.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
            if ret == -1 {
                Err(Error::last())
            } else {
                Ok(Xattr::size(ret as u32))
            }
        } else {
            let mut buf = vec![0u8; size];
            let ret = unsafe {
                fgetxattr(
                    fd.as_raw_fd(),
                    name.as_ptr(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    size,
                )
            };
            if ret == -1 {
                Err(Error::last())
            } else {
                buf.truncate(ret as usize);
                Ok(Xattr::data(buf))
            }
        }
    })
    .await?
}

async fn async_listxattr(path: CString, size: usize) -> Result<Xattr> {
    spawn_blocking(move || {
        if size == 0 {
            let ret = unsafe { llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
            if ret == -1 {
                Err(Error::last())
            } else {
                Ok(Xattr::size(ret as u32))
            }
        } else {
            let mut buf = vec![0u8; size];
            let ret =
                unsafe { llistxattr(path.as_ptr(), buf.as_mut_ptr() as *mut libc::c_char, size) };
            if ret == -1 {
                Err(Error::last())
            } else {
                buf.truncate(ret as usize);
                Ok(Xattr::data(buf))
            }
        }
    })
    .await?
}

async fn async_flistxattr(fd: SharedFd, size: usize) -> Result<Xattr> {
    spawn_blocking(move || {
        if size == 0 {
            let ret = unsafe { flistxattr(fd.as_raw_fd(), std::ptr::null_mut(), 0) };
            if ret == -1 {
                Err(Error::last())
            } else {
                Ok(Xattr::size(ret as u32))
            }
        } else {
            let mut buf = vec![0u8; size];
            let ret =
                unsafe { flistxattr(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_char, size) };
            if ret == -1 {
                Err(Error::last())
            } else {
                buf.truncate(ret as usize);
                Ok(Xattr::data(buf))
            }
        }
    })
    .await?
}

async fn async_removexattr(path: CString, name: Arc<CString>) -> Result<()> {
    spawn_blocking(move || {
        let ret = unsafe { lremovexattr(path.as_ptr(), name.as_ptr()) };
        if ret == -1 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await?
}

async fn async_fremovexattr(fd: SharedFd, name: Arc<CString>) -> Result<()> {
    spawn_blocking(move || {
        let ret = unsafe { fremovexattr(fd.as_raw_fd(), name.as_ptr()) };
        if ret == -1 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await?
}

async fn async_read(fd: RawFd, count: usize, offset: i64) -> Result<Vec<u8>> {
    spawn_blocking(move || unsafe {
        let mut buf = vec![0; count];
        let ret = libc::pread(fd, buf.as_ptr() as *mut c_void, count, offset);
        if ret == -1 {
            Err(Error::last())
        } else {
            buf.resize(ret as usize, 0);
            Ok(buf)
        }
    })
    .await?
}

async fn async_write(fd: RawFd, data: Vec<u8>, offset: i64) -> Result<isize> {
    spawn_blocking(move || unsafe {
        let ret = libc::pwrite(fd, data.as_ptr() as *const c_void, data.len(), offset);
        if ret == -1 {
            Err(Error::last())
        } else {
            Ok(ret)
        }
    })
    .await?
}

async fn async_stat(path: &Path) -> Result<stat::FileStat> {
    let path_clone = path.to_path_buf();
    trace!("async read stat from path {}", path_clone.display());
    Ok(spawn_blocking(move || stat::lstat(&path_clone)).await??)
}

async fn async_lchown(path: &Path, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || {
        fchownat(
            AT_FDCWD,
            &path_clone,
            uid.map(Uid::from_raw),
            gid.map(Gid::from_raw),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
    })
    .await??;
    Ok(())
}

async fn async_fchmodat(path: &Path, mode: u32) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || {
        stat::fchmodat(
            AT_FDCWD,
            &path_clone,
            stat::Mode::from_bits_truncate(mode),
            stat::FchmodatFlags::FollowSymlink,
        )
    })
    .await??;
    Ok(())
}

async fn async_truncate(path: &Path, len: i64) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || truncate(&path_clone, len)).await??;
    Ok(())
}

async fn async_utimensat(path: CString, times: [libc::timespec; 2]) -> Result<()> {
    spawn_blocking(move || unsafe {
        let path_ptr = path.as_ptr();
        let ret = libc::utimensat(
            libc::AT_FDCWD,
            path_ptr,
            &times as *const [libc::timespec; 2] as *const libc::timespec,
            libc::AT_SYMLINK_NOFOLLOW,
        );

        if ret != 0 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await??;
    Ok(())
}

async fn async_readlink(path: &Path) -> Result<OsString> {
    let path_clone = path.to_path_buf();
    Ok(spawn_blocking(move || readlink(&path_clone)).await??)
}

async fn async_mknod(path: CString, mode: u32, rdev: u64) -> Result<()> {
    spawn_blocking(move || {
        let path_ptr = path.as_ptr();
        let ret = unsafe { libc::mknod(path_ptr, mode, rdev) };

        if ret != 0 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await?
}

async fn async_mkdir(path: &Path, mode: stat::Mode) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || mkdir(&path_clone, mode)).await??;
    Ok(())
}

async fn async_unlink(path: &Path) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || unlink(&path_clone)).await??;
    Ok(())
}

async fn async_rmdir(path: CString) -> Result<()> {
    spawn_blocking(move || {
        let path_ptr = path.as_ptr();
        let ret = unsafe { libc::rmdir(path_ptr) };

        if ret != 0 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await?
}

async fn async_open_owned(path: &Path, filtered_flags: OFlag, mode: stat::Mode) -> Result<OwnedFd> {
    let path_clone = path.to_path_buf();
    let fd = spawn_blocking(move || open(&path_clone, filtered_flags, mode)).await??;
    Ok(fd)
}

async fn async_close(fd: RawFd) -> Result<()> {
    Ok(spawn_blocking(move || close(fd)).await??)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AllowedIoctl {
    cmd: u32,
    in_len: usize,
    out_lens: &'static [usize],
    buf_len: usize,
    reply_len: usize,
}

// Explicit allowlist of fixed-size, read-only filesystem ioctls that require
// no privileges beyond holding an open descriptor and cannot write past `buf_len`.
const FS_IOC_GETFLAGS: u32 = 0x8008_6601;
const FS_IOC_GETVERSION: u32 = 0x8008_7601;
const FS_IOC_FSGETXATTR: u32 = 0x801c_581f;
const FS_IOC_GETFSLABEL: u32 = 0x8100_9431;

const ALLOWED_IOCTLS: &[AllowedIoctl] = &[
    // Both FS_IOC_GETFLAGS and FS_IOC_GETVERSION encode sizeof(long) (8) in
    // their 64-bit ioctl numbers, but Linux filesystems and callers like
    // e2fsprogs (lsattr) read/write a 4-byte int. Linux >= 5.13
    // fuse_fileattr_get sends out_size = 4 for FS_IOC_GETFLAGS, while older
    // kernels and FS_IOC_GETVERSION send out_size = 8. Cap replies to 4 bytes
    // so FUSE never overwrites memory past a caller's 4-byte buffer.
    AllowedIoctl {
        cmd: FS_IOC_GETFLAGS,
        in_len: 0,
        out_lens: &[4, 8],
        buf_len: 8,
        reply_len: 4,
    },
    AllowedIoctl {
        cmd: FS_IOC_GETVERSION,
        in_len: 0,
        out_lens: &[8],
        buf_len: 8,
        reply_len: 4,
    },
    AllowedIoctl {
        cmd: FS_IOC_FSGETXATTR,
        in_len: 0,
        out_lens: &[28],
        buf_len: 28,
        reply_len: 28,
    },
    AllowedIoctl {
        cmd: FS_IOC_GETFSLABEL,
        in_len: 0,
        out_lens: &[256],
        buf_len: 256,
        reply_len: 256,
    },
];

fn validate_ioctl(
    flags: IoctlFlags,
    cmd: u32,
    in_len: usize,
    out_size: u32,
) -> Result<(usize, usize)> {
    if (flags.bits() & !IoctlFlags::FUSE_IOCTL_DIR.bits()) != 0 {
        return Err(Error::Sys(Errno::ENOTTY));
    }

    let Some(spec) = ALLOWED_IOCTLS.iter().find(|entry| entry.cmd == cmd) else {
        return Err(Error::Sys(Errno::ENOTTY));
    };

    let out_len = out_size as usize;
    if in_len != spec.in_len || !spec.out_lens.contains(&out_len) {
        return Err(Error::Sys(Errno::EINVAL));
    }

    let reply_len = spec.reply_len.min(out_len);
    debug_assert!(in_len <= spec.buf_len && reply_len <= spec.buf_len);
    Ok((spec.buf_len, reply_len))
}

async fn async_ioctl(
    fd: SharedFd,
    cmd: u32,
    in_data: Vec<u8>,
    out_len: usize,
    buf_len: usize,
) -> Result<(i32, Vec<u8>)> {
    spawn_blocking(move || {
        let mut buf = vec![0u8; buf_len];
        buf[..in_data.len()].copy_from_slice(&in_data);
        let ret = unsafe { libc::ioctl(fd.as_raw_fd(), cmd as libc::Ioctl, buf.as_mut_ptr()) };
        if ret == -1 {
            Err(Error::last())
        } else {
            buf.truncate(out_len);
            Ok((ret, buf))
        }
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn getattr_test_fs(name: &str) -> (PathBuf, HookFs) {
        let directory = std::env::temp_dir().join(format!(
            "toda-getattr-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let fs = HookFs::new(
            directory.with_extension("visible"),
            &directory,
            MultiInjector::build(Vec::new()).unwrap(),
        );
        (directory, fs)
    }

    #[tokio::test]
    async fn getattr_unlinked_file_uses_descriptor_and_original_filter_path() {
        let (directory, fs) = getattr_test_fs("unlink");
        let file = fs
            .create(
                1,
                "file".into(),
                0o600,
                0,
                libc::O_CREAT | libc::O_RDWR,
                Uid::current().as_raw(),
                Gid::current().as_raw(),
            )
            .await
            .unwrap();
        let ino = file.attr.ino.0;
        std::fs::write(directory.join("file"), b"old").unwrap();
        fs.unlink(1, "file".into()).await.unwrap();
        std::fs::write(directory.join("file"), b"replacement").unwrap();
        let replacement = fs.lookup(1, "file".into()).await.unwrap().stat;
        assert_ne!(replacement.ino.0, ino);
        assert_eq!(replacement.size, 11);

        for fh in [Some(file.fh), None] {
            let attr = fs.getattr(ino, fh).await.unwrap().attr;
            assert_eq!(attr.ino.0, ino);
            assert_eq!(attr.size, 3);
            assert_eq!(attr.nlink, 0);
        }

        let visible_path = fs.rebuild_path(directory.join("file")).unwrap();
        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_path, "methods": ["GETATTR"],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        fs.enable_injection();
        for fh in [Some(file.fh), None] {
            assert!(matches!(
                fs.getattr(ino, fh).await,
                Err(Error::Sys(Errno::EIO))
            ));
        }

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "attrOverride", "path": visible_path,
                "percent": 100, "size": 123, "perm": 0o400
            }]))
            .unwrap(),
        )
        .unwrap();
        for fh in [Some(file.fh), None] {
            let attr = fs.getattr(ino, fh).await.unwrap().attr;
            assert_eq!(attr.ino.0, ino);
            assert_eq!(attr.nlink, 0);
            assert_eq!(attr.size, 123);
            assert_eq!(attr.perm, 0o400);
        }
        fs.release(ino, file.fh, 0, None, false).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn getattr_renamed_open_file_filters_by_current_visible_path() {
        let (directory, fs) = getattr_test_fs("rename-filter");
        std::fs::write(directory.join("old"), b"contents").unwrap();
        let original = fs.lookup(1, "old".into()).await.unwrap().stat;
        let handle = fs.open(original.ino.0, libc::O_RDONLY).await.unwrap().fh;
        fs.rename(1, "old".into(), 1, "new".into(), 0)
            .await
            .unwrap();
        fs.enable_injection();

        for (name, matches) in [("new", true), ("old", false)] {
            let visible_path = directory.with_extension("visible").join(name);
            *fs.injector.write().await = MultiInjector::build(
                serde_json::from_value(serde_json::json!([{
                    "type": "fault", "path": visible_path, "methods": ["GETATTR"],
                    "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
                }]))
                .unwrap(),
            )
            .unwrap();
            for fh in [Some(handle), None] {
                let result = fs.getattr(original.ino.0, fh).await;
                if matches {
                    assert!(matches!(result, Err(Error::Sys(Errno::EIO))));
                } else {
                    let attr = result.unwrap().attr;
                    assert_eq!(attr.ino, original.ino);
                    assert_eq!(attr.size, original.size);
                    assert_eq!(attr.perm, original.perm);
                    assert_eq!(attr.nlink, 1);
                }
            }

            *fs.injector.write().await = MultiInjector::build(
                serde_json::from_value(serde_json::json!([{
                    "type": "attrOverride", "path": visible_path,
                    "percent": 100, "size": 123, "perm": 0o400
                }]))
                .unwrap(),
            )
            .unwrap();
            for fh in [Some(handle), None] {
                let attr = fs.getattr(original.ino.0, fh).await.unwrap().attr;
                assert_eq!(attr.ino, original.ino);
                assert_eq!(attr.nlink, 1);
                assert_eq!(attr.size, if matches { 123 } else { original.size });
                assert_eq!(attr.perm, if matches { 0o400 } else { original.perm });
            }

            *fs.injector.write().await = MultiInjector::build(Vec::new()).unwrap();
            for fh in [Some(handle), None] {
                let attr = fs.getattr(original.ino.0, fh).await.unwrap().attr;
                assert_eq!(attr.ino, original.ino);
                assert_eq!(attr.size, original.size);
                assert_eq!(attr.perm, original.perm);
                assert_eq!(attr.nlink, 1);
            }
        }
        assert_eq!(std::fs::read(directory.join("new")).unwrap(), b"contents");
        fs.release(original.ino.0, handle, 0, None, false)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn getattr_rename_overwrite_filters_by_remaining_hard_link() {
        let (directory, fs) = getattr_test_fs("rename-hard-link");
        std::fs::write(directory.join("source"), b"replacement").unwrap();
        std::fs::write(directory.join("destination"), b"old").unwrap();
        std::fs::hard_link(directory.join("destination"), directory.join("alias")).unwrap();
        let alias = fs.lookup(1, "alias".into()).await.unwrap().stat;
        let destination = fs.lookup(1, "destination".into()).await.unwrap().stat;
        assert_eq!(alias.ino, destination.ino);
        assert_eq!(destination.nlink, 2);
        let handle = fs.open(destination.ino.0, libc::O_RDONLY).await.unwrap().fh;
        fs.rename(1, "source".into(), 1, "destination".into(), 0)
            .await
            .unwrap();
        let replacement = fs.lookup(1, "destination".into()).await.unwrap().stat;
        assert_ne!(replacement.ino, destination.ino);
        assert_eq!(replacement.size, 11);

        for fh in [Some(handle), None] {
            let attr = fs.getattr(destination.ino.0, fh).await.unwrap().attr;
            assert_eq!(attr.ino, destination.ino);
            assert_eq!(attr.size, 3);
            assert_eq!(attr.nlink, 1);
        }
        fs.enable_injection();
        for (name, matches) in [("alias", true), ("destination", false)] {
            *fs.injector.write().await = MultiInjector::build(
                serde_json::from_value(serde_json::json!([{
                    "type": "fault", "path": directory.with_extension("visible").join(name),
                    "methods": ["GETATTR"], "percent": 100,
                    "faults": [{"errno": libc::EIO, "weight": 1}]
                }]))
                .unwrap(),
            )
            .unwrap();
            for fh in [Some(handle), None] {
                let result = fs.getattr(destination.ino.0, fh).await;
                if matches {
                    assert!(matches!(result, Err(Error::Sys(Errno::EIO))));
                } else {
                    let attr = result.unwrap().attr;
                    assert_eq!(attr.ino, destination.ino);
                    assert_eq!(attr.size, 3);
                    assert_eq!(attr.nlink, 1);
                }
            }
        }
        *fs.injector.write().await = MultiInjector::build(Vec::new()).unwrap();
        for fh in [Some(handle), None] {
            let attr = fs.getattr(destination.ino.0, fh).await.unwrap().attr;
            assert_eq!(attr.ino, destination.ino);
            assert_eq!(attr.size, 3);
            assert_eq!(attr.nlink, 1);
        }
        fs.release(destination.ino.0, handle, 0, None, false)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn getattr_rename_overwrite_preserves_open_inode() {
        let (directory, fs) = getattr_test_fs("rename");
        std::fs::write(directory.join("source"), b"replacement").unwrap();
        std::fs::write(directory.join("destination"), b"old").unwrap();
        let source = fs.lookup(1, "source".into()).await.unwrap().stat;
        let destination = fs.lookup(1, "destination".into()).await.unwrap().stat;
        let source_fh = fs.open(source.ino.0, libc::O_RDONLY).await.unwrap().fh;
        let destination_fh = fs.open(destination.ino.0, libc::O_RDONLY).await.unwrap().fh;
        fs.rename(1, "source".into(), 1, "destination".into(), 0)
            .await
            .unwrap();

        for fh in [Some(destination_fh), None, Some(source_fh)] {
            let attr = fs.getattr(destination.ino.0, fh).await.unwrap().attr;
            assert_eq!(attr.ino, destination.ino);
            assert_eq!(attr.size, 3);
            assert_eq!(attr.nlink, 0);
        }
        let replacement = fs.lookup(1, "destination".into()).await.unwrap().stat;
        assert_eq!(replacement.ino, source.ino);
        assert_eq!(replacement.size, 11);
        fs.release(source.ino.0, source_fh, 0, None, false)
            .await
            .unwrap();
        fs.release(destination.ino.0, destination_fh, 0, None, false)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn getattr_latency_does_not_block_unrelated_release() {
        let (directory, fs) = getattr_test_fs("latency");
        std::fs::write(directory.join("delayed"), b"delayed").unwrap();
        std::fs::write(directory.join("other"), b"other").unwrap();
        let delayed_ino = fs.lookup(1, "delayed".into()).await.unwrap().stat.ino.0;
        let other_ino = fs.lookup(1, "other".into()).await.unwrap().stat.ino.0;
        let delayed_fh = fs.open(delayed_ino, libc::O_RDONLY).await.unwrap().fh;
        let other_fh = fs.open(other_ino, libc::O_RDONLY).await.unwrap().fh;
        let visible_path = fs.rebuild_path(directory.join("delayed")).unwrap();
        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "latency", "path": visible_path, "methods": ["GETATTR"],
                "percent": 100, "latency": "10s"
            }]))
            .unwrap(),
        )
        .unwrap();
        fs.enable_injection();
        let fs = std::sync::Arc::new(fs);
        let delayed_fs = fs.clone();
        let request =
            tokio::spawn(async move { delayed_fs.getattr(delayed_ino, Some(delayed_fh)).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while fs.injector.try_write().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let release = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fs.release(other_ino, other_fh, 0, None, false),
        )
        .await;
        if release.is_ok() {
            fs.release(delayed_ino, delayed_fh, 0, None, false)
                .await
                .unwrap();
            assert!(!request.is_finished());
            fs.unlink(1, "delayed".into()).await.unwrap();
            std::fs::write(directory.join("delayed"), b"replacement").unwrap();
        }
        fs.injector.read().await.interrupt();
        let attr = request.await.unwrap().unwrap().attr;
        if release.is_err() {
            fs.release(other_ino, other_fh, 0, None, false)
                .await
                .unwrap();
            fs.release(delayed_ino, delayed_fh, 0, None, false)
                .await
                .unwrap();
        }
        std::fs::remove_dir_all(directory).unwrap();
        release
            .expect("GETATTR latency blocked an unrelated release")
            .unwrap();
        assert_eq!(attr.ino.0, delayed_ino);
        assert_eq!(attr.size, 7);
        assert_eq!(attr.nlink, 0);
    }

    #[tokio::test]
    async fn getattr_directory_handle_collision_uses_directory_path() {
        let (directory, fs) = getattr_test_fs("directory");
        std::fs::write(directory.join("file"), b"file").unwrap();
        std::fs::create_dir(directory.join("dir")).unwrap();
        let file = fs.lookup(1, "file".into()).await.unwrap().stat;
        let dir = fs.lookup(1, "dir".into()).await.unwrap().stat;
        let file_fh = fs.open(file.ino.0, libc::O_RDONLY).await.unwrap().fh;
        let dir_fh = fs.opendir(dir.ino.0, libc::O_RDONLY).await.unwrap().fh;
        assert_eq!(file_fh, dir_fh);

        for fh in [Some(dir_fh), None] {
            let attr = fs.getattr(dir.ino.0, fh).await.unwrap().attr;
            assert_eq!(attr.ino, dir.ino);
            assert_eq!(attr.kind, FileType::Directory);
        }
        fs.release(file.ino.0, file_fh, 0, None, false)
            .await
            .unwrap();
        fs.releasedir(dir.ino.0, dir_fh, 0).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn removing_paths_preserves_the_last_remaining_link() {
        let mut node = Node::default();
        node.insert(PathBuf::from("first"));
        node.insert(PathBuf::from("second"));
        node.insert(PathBuf::from("third"));
        node.insert(PathBuf::from("first"));
        assert_eq!(node.get_path(), Some(Path::new("third")));

        node.remove(Path::new("second"));
        assert_eq!(node.get_path(), Some(Path::new("third")));
        node.remove(Path::new("third"));
        assert_eq!(node.get_path(), Some(Path::new("first")));
        node.remove(Path::new("first"));
        assert_eq!(node.get_path(), None);
    }

    #[tokio::test]
    async fn backing_file_stays_open_until_release() {
        let directory = std::env::temp_dir();
        let name = OsString::from(format!(
            "toda-fd-lifetime-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = directory.join(&name);
        drop(std::fs::File::create_new(&path).unwrap());
        let fs = HookFs::new(
            &directory,
            &directory,
            MultiInjector::build(Vec::new()).unwrap(),
        );
        let ino = fs.lookup(1, name).await.unwrap().stat.ino.0;
        let fh = fs.open(ino, libc::O_RDWR).await.unwrap().fh;
        let fd = fs.opened_files.read().await.get(fh as usize).unwrap().fd;
        let descriptor_path = PathBuf::from(format!("/proc/self/fd/{}", fd));
        let target = std::fs::canonicalize(&path).unwrap();
        assert_eq!(std::fs::read_link(&descriptor_path).unwrap(), target);

        let written = fs
            .write(ino, fh, 0, b"still open".to_vec(), 0, 0, None)
            .await
            .unwrap();
        assert_eq!(written.size, 10);
        fs.flush(ino, fh, 0).await.unwrap();
        fs.fsync(ino, fh, false).await.unwrap();
        let data = fs.read(ino, fh, 0, 10, 0, None).await.unwrap().data;
        assert_eq!(data, b"still open");
        assert_eq!(std::fs::read(&path).unwrap(), b"still open");

        fs.release(ino, fh, 0, None, false).await.unwrap();
        // A different thread can reuse the descriptor number after release.
        assert_ne!(std::fs::read_link(&descriptor_path).ok(), Some(target));
        assert!(matches!(
            fs.read(ino, fh, 0, 10, 0, None).await,
            Err(Error::FhNotFound { .. })
        ));
        std::fs::remove_file(path).unwrap();
    }

    fn backing_ioctl(
        path: &Path,
        cmd: u32,
        in_data: &[u8],
        out_size: usize,
        buf_len: usize,
    ) -> std::result::Result<(i32, Vec<u8>), Errno> {
        let file = std::fs::File::open(path).unwrap();
        let mut buf = vec![0u8; buf_len];
        buf[..in_data.len()].copy_from_slice(in_data);
        let ret = unsafe { libc::ioctl(file.as_raw_fd(), cmd as libc::Ioctl, buf.as_mut_ptr()) };
        if ret == -1 {
            Err(Errno::last())
        } else {
            buf.truncate(out_size);
            Ok((ret, buf))
        }
    }

    #[test]
    fn validate_ioctl_enforces_allowlist_flags_and_sizes() {
        for flags in [IoctlFlags::empty(), IoctlFlags::FUSE_IOCTL_DIR] {
            assert_eq!(
                validate_ioctl(flags, FS_IOC_GETFLAGS, 0, 4).unwrap(),
                (8, 4)
            );
            assert_eq!(
                validate_ioctl(flags, FS_IOC_GETFLAGS, 0, 8).unwrap(),
                (8, 4)
            );
            assert_eq!(
                validate_ioctl(flags, FS_IOC_GETVERSION, 0, 8).unwrap(),
                (8, 4)
            );
            assert_eq!(
                validate_ioctl(flags, FS_IOC_FSGETXATTR, 0, 28).unwrap(),
                (28, 28)
            );
            assert_eq!(
                validate_ioctl(flags, FS_IOC_GETFSLABEL, 0, 256).unwrap(),
                (256, 256)
            );
        }

        for (cmd, bad_in, bad_out) in [
            (FS_IOC_GETFLAGS, 0, 2),
            (FS_IOC_GETFLAGS, 4, 4),
            (FS_IOC_GETVERSION, 0, 4),
            (FS_IOC_GETVERSION, 8, 8),
            (FS_IOC_FSGETXATTR, 0, 4),
            (FS_IOC_FSGETXATTR, 1, 28),
            (FS_IOC_GETFSLABEL, 0, 128),
            (FS_IOC_GETFSLABEL, 1, 256),
        ] {
            assert!(matches!(
                validate_ioctl(IoctlFlags::empty(), cmd, bad_in, bad_out),
                Err(Error::Sys(Errno::EINVAL))
            ));
        }

        for disallowed in [
            IoctlFlags::FUSE_IOCTL_COMPAT,
            IoctlFlags::FUSE_IOCTL_UNRESTRICTED,
            IoctlFlags::FUSE_IOCTL_RETRY,
            IoctlFlags::FUSE_IOCTL_32BIT,
            IoctlFlags::FUSE_IOCTL_COMPAT_X32,
            IoctlFlags::from_bits_retain(1 << 31),
        ] {
            assert!(matches!(
                validate_ioctl(disallowed, FS_IOC_GETFLAGS, 0, 4),
                Err(Error::Sys(Errno::ENOTTY))
            ));
        }

        for (cmd, in_len, out_size) in [
            (libc::TCGETS as u32, 0, 0),
            (0xc0c0_583b, 192, 192), // FS_IOC_GETFSMAP
            (0x4100_9432, 256, 0),   // FS_IOC_SETFSLABEL
            (0x4008_6602, 4, 0),     // FS_IOC_SETFLAGS
            (0x401c_5820, 28, 0),    // FS_IOC_FSSETXATTR
            (0x4008_7602, 8, 0),     // FS_IOC_SETVERSION
            (0xc018_5879, 24, 24),   // FITRIM
            (0xc020_660b, 32, 32),   // FS_IOC_FIEMAP
        ] {
            assert!(matches!(
                validate_ioctl(IoctlFlags::empty(), cmd, in_len, out_size),
                Err(Error::Sys(Errno::ENOTTY))
            ));
        }
    }

    #[tokio::test]
    async fn ioctl_passthrough_for_files_and_directories() {
        let (directory, fs) = getattr_test_fs("ioctl-passthrough");
        let file_path = directory.join("file");
        let dir_path = directory.join("dir");
        std::fs::write(&file_path, b"payload").unwrap();
        std::fs::create_dir(&dir_path).unwrap();

        let file_stat = fs.lookup(1, "file".into()).await.unwrap().stat;
        let dir_stat = fs.lookup(1, "dir".into()).await.unwrap().stat;
        let file_fh = fs.open(file_stat.ino.0, libc::O_RDWR).await.unwrap().fh;
        let dir_fh = fs.opendir(dir_stat.ino.0, libc::O_RDONLY).await.unwrap().fh;
        assert_eq!(file_fh, dir_fh);

        for (cmd, in_data, out_size) in [
            (libc::TCGETS as u32, Vec::new(), 0),
            (0x4008_6602, vec![0u8; 4], 0),     // FS_IOC_SETFLAGS
            (0x4100_9432, vec![0u8; 256], 0),   // FS_IOC_SETFSLABEL
            (0xc0c0_583b, vec![0u8; 192], 192), // FS_IOC_GETFSMAP
        ] {
            assert!(matches!(
                fs.ioctl(
                    file_stat.ino.0,
                    file_fh,
                    IoctlFlags::empty(),
                    cmd,
                    in_data,
                    out_size
                )
                .await,
                Err(Error::Sys(Errno::ENOTTY))
            ));
        }

        for (ino, fh, flags, path) in [
            (file_stat.ino.0, file_fh, IoctlFlags::empty(), &file_path),
            (
                dir_stat.ino.0,
                dir_fh,
                IoctlFlags::FUSE_IOCTL_DIR,
                &dir_path,
            ),
        ] {
            for (cmd, out_size, reply_len, buf_len) in [
                (FS_IOC_GETFLAGS, 4u32, 4usize, 8usize),
                (FS_IOC_GETFLAGS, 8u32, 4usize, 8usize),
                (FS_IOC_FSGETXATTR, 28u32, 28usize, 28usize),
                (FS_IOC_GETVERSION, 8u32, 4usize, 8usize),
                (FS_IOC_GETFSLABEL, 256u32, 256usize, 256usize),
            ] {
                let expected = backing_ioctl(path, cmd, &[], reply_len, buf_len);
                let actual = fs.ioctl(ino, fh, flags, cmd, Vec::new(), out_size).await;
                match (expected, actual) {
                    (Ok((ret, data)), Ok(reply)) => {
                        assert_eq!(reply.result, ret);
                        assert_eq!(reply.data.len(), reply_len);
                        assert_eq!(reply.data, data);
                    }
                    (Err(exp_err), Err(Error::Sys(act_err))) => {
                        assert_eq!(act_err, exp_err);
                    }
                    (exp, act) => {
                        panic!(
                            "ioctl {:#x} mismatch: expected {:?}, got {:?}",
                            cmd, exp, act
                        )
                    }
                }
            }
        }

        fs.release(file_stat.ino.0, file_fh, 0, None, false)
            .await
            .unwrap();
        fs.releasedir(dir_stat.ino.0, dir_fh, 0).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn make_entry(
        overridden_ino: Option<u64>,
        backing_dev: u64,
        backing_ino: u64,
        kind: FileType,
        path: &str,
        identity: BackingIdentity,
        exclusive_create: bool,
    ) -> EntryRegistration {
        EntryRegistration {
            overridden_ino,
            backing_dev,
            backing_ino,
            kind,
            path: PathBuf::from(path),
            identity,
            exclusive_create,
            already_unlinked: false,
        }
    }

    fn test_inode_map() -> InodeMap {
        let mut map = InodeMap::new("/mnt");
        map.primary_dev = Some(1);
        map.root_backing = Some((1, 2));
        map
    }

    #[test]
    fn inode_map_allocates_nonzero_u32_generations_and_wraps() {
        let map = test_inode_map();
        assert_eq!(map.get_generation(FUSE_ROOT_ID), Some(0));

        assert_eq!(InodeMap::avoid_collision(0, None), 1);
        assert_eq!(InodeMap::avoid_collision(0, Some(1)), 2);
        assert_eq!(
            InodeMap::avoid_collision(u32::MAX, None),
            u64::from(u32::MAX)
        );
        assert_eq!(
            InodeMap::avoid_collision(u32::MAX, Some(u64::from(u32::MAX))),
            1
        );
    }

    #[test]
    fn inode_map_detects_file_handle_and_ioctl_reuse_and_preserves_additive_refs() {
        let mut map = test_inode_map();
        let fh_a = BackingIdentity::FileHandle(generation::OpaqueFileHandle {
            handle_type: 1,
            bytes: vec![1, 2, 3],
        });
        let fh_b = BackingIdentity::FileHandle(generation::OpaqueFileHandle {
            handle_type: 1,
            bytes: vec![4, 5, 6],
        });

        let (ino_a, g1) = map.register_entry(make_entry(
            None,
            1,
            10,
            FileType::RegularFile,
            "/mnt/a",
            fh_a.clone(),
            false,
        ));
        assert_eq!(ino_a, 10);
        assert!(g1 >= 1 && g1 <= u64::from(u32::MAX));

        // Same file handle (e.g. hard link) preserves generation and bumps ref_count to 2.
        let (ino_a2, g1_again) = map.register_entry(make_entry(
            None,
            1,
            10,
            FileType::RegularFile,
            "/mnt/a-link",
            fh_a.clone(),
            false,
        ));
        assert_eq!(ino_a2, 10);
        assert_eq!(g1_again, g1);
        assert_eq!(map.nodes.get(&10).unwrap().ref_count, 2);

        // Changed file handle bumps generation and keeps ref_count additive (2 + 1 = 3).
        let (ino_b, g2) = map.register_entry(make_entry(
            None,
            1,
            10,
            FileType::RegularFile,
            "/mnt/b",
            fh_b,
            false,
        ));
        assert_eq!(ino_b, 10);
        assert_ne!(g2, g1);
        assert_eq!(map.nodes.get(&10).unwrap().ref_count, 3);
        assert_eq!(map.get_path(10).unwrap(), Path::new("/mnt/b"));

        // Delayed FORGET for the 2 old lookups must NOT evict the new node.
        map.decrease_ref(10, 2);
        assert_eq!(map.get_generation(10), Some(g2));
        assert_eq!(map.nodes.get(&10).unwrap().ref_count, 1);

        // Final FORGET evicts it; re-lookup of fh_a keeps deterministic generation.
        map.decrease_ref(10, 1);
        assert_eq!(map.get_generation(10), None);
        let (_, g1_after_forget) = map.register_entry(make_entry(
            None,
            1,
            10,
            FileType::RegularFile,
            "/mnt/a-link",
            fh_a,
            false,
        ));
        assert_eq!(g1_after_forget, g1);

        // IoctlVersion tier: upgrade from None and permission fallback to None preserve generation,
        // while a changed IoctlVersion bumps generation.
        let (_, iv1) = map.register_entry(make_entry(
            None,
            1,
            20,
            FileType::RegularFile,
            "/mnt/iv",
            BackingIdentity::None,
            false,
        ));
        assert_eq!(
            map.register_entry(make_entry(
                None,
                1,
                20,
                FileType::RegularFile,
                "/mnt/iv",
                BackingIdentity::IoctlVersion(7),
                false,
            ))
            .1,
            iv1
        );
        assert_eq!(
            map.register_entry(make_entry(
                None,
                1,
                20,
                FileType::RegularFile,
                "/mnt/iv",
                BackingIdentity::None,
                false,
            ))
            .1,
            iv1
        );
        let (_, iv2) = map.register_entry(make_entry(
            None,
            1,
            20,
            FileType::RegularFile,
            "/mnt/iv2",
            BackingIdentity::IoctlVersion(8),
            false,
        ));
        assert_ne!(iv2, iv1);

        // FS_IOC_GETVERSION == 0 maps to non-zero generation 1 and remains stable across FORGET.
        let (_, iv_zero) = map.register_entry(make_entry(
            None,
            1,
            21,
            FileType::RegularFile,
            "/mnt/iv-zero",
            BackingIdentity::IoctlVersion(0),
            false,
        ));
        assert_eq!(iv_zero, 1);
        map.decrease_ref(21, 1);
        assert_eq!(
            map.register_entry(make_entry(
                None,
                1,
                21,
                FileType::RegularFile,
                "/mnt/iv-zero",
                BackingIdentity::IoctlVersion(0),
                false,
            ))
            .1,
            1
        );
    }

    #[test]
    fn inode_map_fallback_reuse_and_forget_edge_cases() {
        let mut map = test_inode_map();
        // Root inode cannot be forgotten.
        map.decrease_ref(FUSE_ROOT_ID, 100);
        assert_eq!(map.get_path(FUSE_ROOT_ID).unwrap(), Path::new("/mnt"));

        let (_, g1) = map.register_entry(make_entry(
            None,
            1,
            30,
            FileType::RegularFile,
            "/mnt/one",
            BackingIdentity::None,
            false,
        ));
        // Still linked (or hard link removed with unlinked = false): should NOT bump generation,
        // even after FORGET on the removed link and >4096 unrelated FORGETs.
        map.mark_path_removed(30, "/mnt/one", false);
        map.decrease_ref(30, 1);
        for other_ino in 1_000..6_000u64 {
            let (assigned, _) = map.register_entry(make_entry(
                None,
                1,
                other_ino,
                FileType::RegularFile,
                &format!("/mnt/other-{}", other_ino),
                BackingIdentity::None,
                true,
            ));
            map.decrease_ref(assigned, 1);
        }
        assert!(map.fallback_generations.is_empty());
        assert_eq!(
            map.register_entry(make_entry(
                None,
                1,
                30,
                FileType::RegularFile,
                "/mnt/two",
                BackingIdentity::None,
                false,
            ))
            .1,
            g1
        );

        // Unlinked and all paths removed -> reused on next lookup.
        map.mark_path_removed(30, "/mnt/two", true);
        let (_, g2) = map.register_entry(make_entry(
            None,
            1,
            30,
            FileType::RegularFile,
            "/mnt/three",
            BackingIdentity::None,
            false,
        ));
        assert_ne!(g2, g1);

        // Unlink + full FORGET + reuse bumps generation, and subsequent FORGET keeps the new one.
        map.mark_path_removed(30, "/mnt/three", true);
        map.decrease_ref(30, 2);
        assert_eq!(map.get_generation(30), None);
        let (_, g2_reused) = map.register_entry(make_entry(
            None,
            1,
            30,
            FileType::RegularFile,
            "/mnt/three-b",
            BackingIdentity::None,
            false,
        ));
        assert_ne!(g2_reused, g2);
        map.decrease_ref(30, 1);
        assert_eq!(
            map.register_entry(make_entry(
                None,
                1,
                30,
                FileType::RegularFile,
                "/mnt/three-b",
                BackingIdentity::None,
                false,
            ))
            .1,
            g2_reused
        );

        // Exclusive create forces new generation even without prior unlink.
        let (_, g3) = map.register_entry(make_entry(
            None,
            1,
            30,
            FileType::RegularFile,
            "/mnt/four",
            BackingIdentity::None,
            true,
        ));
        assert_ne!(g3, g2_reused);

        // Kind change forces new generation.
        let (_, g4) = map.register_entry(make_entry(
            None,
            1,
            30,
            FileType::Directory,
            "/mnt/dir",
            BackingIdentity::None,
            false,
        ));
        assert_ne!(g4, g3);

        // Backing dev change uses a distinct virtual nodeid without clobbering primary node 30.
        let (sub_ino, _) = map.register_entry(make_entry(
            None,
            2,
            30,
            FileType::Directory,
            "/mnt/sub/dir",
            BackingIdentity::None,
            false,
        ));
        assert_ne!(sub_ino, 30);
        assert_eq!(map.get_generation(30), Some(g4));
    }

    #[test]
    fn inode_map_isolates_submount_inodes_and_root_id() {
        let mut map = InodeMap::new("/mnt");
        map.primary_dev = Some(10);

        let fh_primary = BackingIdentity::FileHandle(generation::OpaqueFileHandle {
            handle_type: 1,
            bytes: vec![1, 0, 0, 4],
        });
        let fh_sub1 = BackingIdentity::FileHandle(generation::OpaqueFileHandle {
            handle_type: 1,
            bytes: vec![2, 0, 0, 4],
        });
        let fh_sub2_root = BackingIdentity::FileHandle(generation::OpaqueFileHandle {
            handle_type: 1,
            bytes: vec![3, 0, 0, 1],
        });

        // Primary mount keeps real st_ino when != FUSE_ROOT_ID.
        let (p_ino, p_gen) = map.register_entry(make_entry(
            None,
            10,
            4,
            FileType::RegularFile,
            "/mnt/primary",
            fh_primary,
            false,
        ));
        assert_eq!(p_ino, 4);

        // Submount file with same st_ino=4 gets a virtual nodeid and leaves primary node 4 intact.
        let (s1_ino, s1_gen) = map.register_entry(make_entry(
            None,
            20,
            4,
            FileType::RegularFile,
            "/mnt/sub1/f",
            fh_sub1.clone(),
            false,
        ));
        assert!(s1_ino >= VIRTUAL_INO_BASE);
        assert_ne!(s1_ino, p_ino);
        assert_eq!(map.get_generation(p_ino), Some(p_gen));
        assert_eq!(map.get_path(p_ino).unwrap(), Path::new("/mnt/primary"));

        // Submount root with st_ino=1 does not collide with FUSE_ROOT_ID.
        let (s2_root_ino, _) = map.register_entry(make_entry(
            None,
            30,
            1,
            FileType::Directory,
            "/mnt/sub2",
            fh_sub2_root,
            false,
        ));
        assert!(s2_root_ino >= VIRTUAL_INO_BASE);
        assert_ne!(s2_root_ino, FUSE_ROOT_ID);
        assert_eq!(map.get_path(FUSE_ROOT_ID).unwrap(), Path::new("/mnt"));

        // Hard link and re-lookup after FORGET on submount reuse the same virtual nodeid and gen.
        let (s1_link_ino, s1_link_gen) = map.register_entry(make_entry(
            None,
            20,
            4,
            FileType::RegularFile,
            "/mnt/sub1/f-link",
            fh_sub1.clone(),
            false,
        ));
        assert_eq!((s1_link_ino, s1_link_gen), (s1_ino, s1_gen));
        assert_eq!(map.resolve_existing_fuse_ino(20, 4, None), Some(s1_ino));
        map.decrease_ref(s1_ino, 2);
        assert_eq!(map.get_generation(s1_ino), None);

        let (s1_reloaded_ino, s1_reloaded_gen) = map.register_entry(make_entry(
            None,
            20,
            4,
            FileType::RegularFile,
            "/mnt/sub1/f-link",
            fh_sub1,
            false,
        ));
        assert_eq!((s1_reloaded_ino, s1_reloaded_gen), (s1_ino, s1_gen));

        // Large submount directory (>65,536 files): readdir on all entries must match subsequent
        // LOOKUP/stat for both the first and last entries without evicting or growing virtual_nodeids.
        let first_d_ino = map.resolve_readdir_ino(20, 10_000);
        let mut last_d_ino = first_d_ino;
        for ino in 10_001..80_000u64 {
            last_d_ino = map.resolve_readdir_ino(20, ino);
        }
        assert!(map.virtual_nodeids.is_empty());
        let (first_lookup_ino, _) = map.register_entry(make_entry(
            None,
            20,
            10_000,
            FileType::RegularFile,
            "/mnt/sub1/file-0",
            BackingIdentity::None,
            false,
        ));
        let (last_lookup_ino, _) = map.register_entry(make_entry(
            None,
            20,
            79_999,
            FileType::RegularFile,
            "/mnt/sub1/file-69999",
            BackingIdentity::None,
            false,
        ));
        assert_eq!(first_lookup_ino, first_d_ino);
        assert_eq!(last_lookup_ino, last_d_ino);
        assert_ne!(first_lookup_ino, last_lookup_ino);
    }

    #[tokio::test]
    async fn entry_operations_return_consistent_nonzero_generations() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let (directory, fs) = getattr_test_fs("generations");
        let uid = Uid::current().as_raw();
        let gid = Gid::current().as_raw();

        let created = fs
            .create(
                1,
                "file".into(),
                0o600,
                0,
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                uid,
                gid,
            )
            .await
            .unwrap();
        assert!(created.generation >= 1 && created.generation <= u64::from(u32::MAX));
        assert_eq!(
            fs.lookup(1, "file".into()).await.unwrap().generation,
            created.generation
        );
        let reopened = fs
            .create(
                1,
                "file".into(),
                0o600,
                0,
                libc::O_CREAT | libc::O_RDWR,
                uid,
                gid,
            )
            .await
            .unwrap();
        assert_eq!(reopened.attr.ino, created.attr.ino);
        assert_eq!(reopened.generation, created.generation);
        fs.release(reopened.attr.ino.0, reopened.fh, 0, None, false)
            .await
            .unwrap();

        // Hard link shares the same generation.
        let linked = fs
            .link(created.attr.ino.0, 1, "file-link".into())
            .await
            .unwrap();
        assert_eq!(linked.stat.ino, created.attr.ino);
        assert_eq!(linked.generation, created.generation);

        // Rename preserves generation.
        fs.rename(1, "file-link".into(), 1, "file-renamed".into(), 0)
            .await
            .unwrap();
        assert_eq!(
            fs.lookup(1, "file-renamed".into())
                .await
                .unwrap()
                .generation,
            created.generation
        );

        // chmod 0000 does not break lookup or change generation.
        std::fs::set_permissions(
            directory.join("file"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        assert_eq!(
            fs.lookup(1, "file".into()).await.unwrap().generation,
            created.generation
        );
        std::fs::set_permissions(
            directory.join("file"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();

        // Unlinking one hard link and FORGETting the inode keeps the surviving link's generation.
        fs.unlink(1, "file-renamed".into()).await.unwrap();
        fs.forget(created.attr.ino.0, 6).await;
        let surviving = fs.lookup(1, "file".into()).await.unwrap();
        assert_eq!(surviving.stat.ino, created.attr.ino);
        assert_eq!(surviving.generation, created.generation);

        // mkdir, mknod (FIFO), and symlink (valid and dangling) all return non-zero u32 generations.
        let dir_entry = fs
            .mkdir(1, "subdir".into(), 0o755, 0, uid, gid)
            .await
            .unwrap();
        assert!(dir_entry.generation >= 1 && dir_entry.generation <= u64::from(u32::MAX));
        assert_eq!(
            fs.lookup(1, "subdir".into()).await.unwrap().generation,
            dir_entry.generation
        );

        let fifo_entry = fs
            .mknod(1, "pipe".into(), libc::S_IFIFO | 0o600, 0, 0, uid, gid)
            .await
            .unwrap();
        assert!(fifo_entry.generation >= 1 && fifo_entry.generation <= u64::from(u32::MAX));
        assert_eq!(
            fs.lookup(1, "pipe".into()).await.unwrap().generation,
            fifo_entry.generation
        );

        let sym_entry = fs
            .symlink(1, "sym".into(), PathBuf::from("file"), uid, gid)
            .await
            .unwrap();
        assert!(sym_entry.generation >= 1 && sym_entry.generation <= u64::from(u32::MAX));
        assert_eq!(
            fs.lookup(1, "sym".into()).await.unwrap().generation,
            sym_entry.generation
        );

        symlink(directory.join("missing"), directory.join("dangling")).unwrap();
        let dangling_entry = fs.lookup(1, "dangling".into()).await.unwrap();
        assert!(dangling_entry.generation >= 1 && dangling_entry.generation <= u64::from(u32::MAX));

        // Partial and full FORGET on a surviving directory preserve the same generation.
        fs.forget(dir_entry.stat.ino.0, 1).await;
        assert_eq!(
            fs.lookup(1, "subdir".into()).await.unwrap().generation,
            dir_entry.generation
        );
        fs.forget(dir_entry.stat.ino.0, 2).await;
        let dir_reloaded = fs.lookup(1, "subdir".into()).await.unwrap();
        assert_eq!(dir_reloaded.generation, dir_entry.generation);

        fs.release(created.attr.ino.0, created.fh, 0, None, false)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn ioctl_fault_and_latency_injection() {
        let (directory, fs) = getattr_test_fs("ioctl-inject");
        let file_path = directory.join("file");
        let other_path = directory.join("other");
        let dir_path = directory.join("dir");
        std::fs::write(&file_path, b"file").unwrap();
        std::fs::write(&other_path, b"other").unwrap();
        std::fs::create_dir(&dir_path).unwrap();

        let file_ino = fs.lookup(1, "file".into()).await.unwrap().stat.ino.0;
        let other_ino = fs.lookup(1, "other".into()).await.unwrap().stat.ino.0;
        let dir_ino = fs.lookup(1, "dir".into()).await.unwrap().stat.ino.0;
        let file_fh = fs.open(file_ino, libc::O_RDONLY).await.unwrap().fh;
        let other_fh = fs.open(other_ino, libc::O_RDONLY).await.unwrap().fh;
        let dir_fh = fs.opendir(dir_ino, libc::O_RDONLY).await.unwrap().fh;

        let visible_file = fs.rebuild_path(&file_path).unwrap();
        let visible_dir = fs.rebuild_path(&dir_path).unwrap();
        let baseline_file = backing_ioctl(&file_path, FS_IOC_GETFLAGS, &[], 4, 8);
        let baseline_other = backing_ioctl(&other_path, FS_IOC_GETFLAGS, &[], 4, 8);
        let baseline_dir = backing_ioctl(&dir_path, FS_IOC_GETFLAGS, &[], 4, 8);

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_file, "methods": ["IOCTL"],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        fs.enable_injection();

        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                4
            )
            .await,
            Err(Error::Sys(Errno::EIO))
        ));

        let other_res = fs
            .ioctl(
                other_ino,
                other_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                4,
            )
            .await;
        match (&baseline_other, other_res) {
            (Ok((ret, data)), Ok(reply)) => {
                assert_eq!(reply.result, *ret);
                assert_eq!(&reply.data, data);
            }
            (Err(exp_err), Err(Error::Sys(act_err))) => assert_eq!(act_err, *exp_err),
            (exp, act) => panic!("unexpected other file ioctl result: {:?} vs {:?}", exp, act),
        }

        let dir_res = fs
            .ioctl(
                dir_ino,
                dir_fh,
                IoctlFlags::FUSE_IOCTL_DIR,
                FS_IOC_GETFLAGS,
                Vec::new(),
                4,
            )
            .await;
        match (&baseline_dir, dir_res) {
            (Ok((ret, data)), Ok(reply)) => {
                assert_eq!(reply.result, *ret);
                assert_eq!(&reply.data, data);
            }
            (Err(exp_err), Err(Error::Sys(act_err))) => assert_eq!(act_err, *exp_err),
            (exp, act) => panic!("unexpected dir ioctl result: {:?} vs {:?}", exp, act),
        }

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_dir, "methods": ["IOCTL"],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            fs.ioctl(
                dir_ino,
                dir_fh,
                IoctlFlags::FUSE_IOCTL_DIR,
                FS_IOC_GETFLAGS,
                Vec::new(),
                4
            )
            .await,
            Err(Error::Sys(Errno::EIO))
        ));

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_file, "methods": ["READ"],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        let file_res = fs
            .ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                4,
            )
            .await;
        match (&baseline_file, file_res) {
            (Ok((ret, data)), Ok(reply)) => {
                assert_eq!(reply.result, *ret);
                assert_eq!(&reply.data, data);
            }
            (Err(exp_err), Err(Error::Sys(act_err))) => assert_eq!(act_err, *exp_err),
            (exp, act) => panic!(
                "READ filter unexpectedly affected ioctl: {:?} vs {:?}",
                exp, act
            ),
        }

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_file, "methods": [],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                4
            )
            .await,
            Err(Error::Sys(Errno::EIO))
        ));
        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                libc::TCGETS as u32,
                Vec::new(),
                0
            )
            .await,
            Err(Error::Sys(Errno::ENOTTY))
        ));
        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                0x4008_6602, // FS_IOC_SETFLAGS
                vec![0u8; 4],
                0
            )
            .await,
            Err(Error::Sys(Errno::ENOTTY))
        ));
        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                2
            )
            .await,
            Err(Error::Sys(Errno::EINVAL))
        ));

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "latency", "path": visible_file, "methods": [],
                "percent": 100, "latency": "10s"
            }]))
            .unwrap(),
        )
        .unwrap();
        let unsupported = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                libc::TCGETS as u32,
                Vec::new(),
                0,
            ),
        )
        .await
        .expect("unsupported ioctl should not be delayed by latency rules");
        assert!(matches!(unsupported, Err(Error::Sys(Errno::ENOTTY))));

        let fs = std::sync::Arc::new(fs);
        let delayed_fs = fs.clone();
        let request = tokio::spawn(async move {
            delayed_fs
                .ioctl(
                    file_ino,
                    file_fh,
                    IoctlFlags::empty(),
                    FS_IOC_GETFLAGS,
                    Vec::new(),
                    4,
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while fs.injector.try_write().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let release_other = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fs.release(other_ino, other_fh, 0, None, false),
        )
        .await;
        let release_target = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fs.release(file_ino, file_fh, 0, None, false),
        )
        .await;
        if release_other.is_ok() && release_target.is_ok() {
            assert!(!request.is_finished());
        }
        fs.injector.read().await.interrupt();
        let delayed_res = request.await.unwrap();
        if release_other.is_err() {
            fs.release(other_ino, other_fh, 0, None, false)
                .await
                .unwrap();
        }
        if release_target.is_err() {
            fs.release(file_ino, file_fh, 0, None, false).await.unwrap();
        }
        fs.releasedir(dir_ino, dir_fh, 0).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();

        release_other
            .expect("IOCTL latency blocked an unrelated release")
            .unwrap();
        release_target
            .expect("IOCTL latency blocked target file release")
            .unwrap();
        match (baseline_file, delayed_res) {
            (Ok((ret, data)), Ok(reply)) => {
                assert_eq!(reply.result, ret);
                assert_eq!(reply.data, data);
            }
            (Err(exp_err), Err(Error::Sys(act_err))) => assert_eq!(act_err, exp_err),
            (exp, act) => panic!("delayed ioctl result mismatch: {:?} vs {:?}", exp, act),
        }
    }

    #[tokio::test]
    async fn getattr_without_fh_skips_stale_generation_descriptor() {
        let (directory, fs) = getattr_test_fs("stale-gen");
        let uid = Uid::current().as_raw();
        let gid = Gid::current().as_raw();

        let old = fs
            .create(
                1,
                "old".into(),
                0o600,
                0,
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                uid,
                gid,
            )
            .await
            .unwrap();
        let ino = old.attr.ino.0;
        std::fs::write(directory.join("old"), b"old content").unwrap();
        fs.unlink(1, "old".into()).await.unwrap();

        std::fs::write(directory.join("new"), b"new contents").unwrap();
        let visible_new = fs.rebuild_path(directory.join("new")).unwrap();
        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "attrOverride",
                "path": visible_new,
                "percent": 100,
                "ino": ino
            }]))
            .unwrap(),
        )
        .unwrap();
        fs.enable_injection();

        let reused = fs.lookup(1, "new".into()).await.unwrap();
        assert_eq!(reused.stat.ino.0, ino);
        assert_ne!(reused.generation, old.generation);

        // Path-based getattr (fh == None) must read the new generation, not old.fh.
        let new_attr = fs.getattr(ino, None).await.unwrap().attr;
        assert_eq!(new_attr.ino.0, ino);
        assert_eq!(new_attr.size, 12);
        assert_eq!(new_attr.nlink, 1);

        // Explicit fd-based getattr (fh == Some(old.fh)) still inspects the old open descriptor.
        let old_attr = fs.getattr(ino, Some(old.fh)).await.unwrap().attr;
        assert_eq!(old_attr.ino.0, ino);
        assert_eq!(old_attr.size, 11);
        assert_eq!(old_attr.nlink, 0);

        fs.release(ino, old.fh, 0, None, false).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn concurrent_rename_does_not_fail_hard_link_open() {
        let (directory, fs) = getattr_test_fs("concurrent-rename-open");
        let fs = Arc::new(fs);
        std::fs::write(directory.join("keep"), b"payload").unwrap();
        std::fs::hard_link(directory.join("keep"), directory.join("move1")).unwrap();

        let keep = fs.lookup(1, "keep".into()).await.unwrap();
        let move1 = fs.lookup(1, "move1".into()).await.unwrap();
        assert_eq!(keep.stat.ino, move1.stat.ino);

        let stop = Arc::new(AtomicBool::new(false));
        let renamer = tokio::spawn({
            let fs = fs.clone();
            let stop = stop.clone();
            async move {
                let mut forward = true;
                while !stop.load(Ordering::Relaxed) {
                    let (src, dst) = if forward {
                        ("move1", "move2")
                    } else {
                        ("move2", "move1")
                    };
                    fs.rename(1, src.into(), 1, dst.into(), 0).await.unwrap();
                    forward = !forward;
                }
            }
        });

        for _ in 0..500 {
            fs.getattr(keep.stat.ino.0, None)
                .await
                .expect("concurrent rename must not fail hard-link getattr");
            let opened = fs
                .open(keep.stat.ino.0, libc::O_RDONLY)
                .await
                .expect("concurrent rename must not fail hard-link open");
            let data = fs
                .read(keep.stat.ino.0, opened.fh, 0, 16, 0, None)
                .await
                .unwrap();
            assert_eq!(data.data, b"payload");
            fs.release(keep.stat.ino.0, opened.fh, 0, None, false)
                .await
                .unwrap();
        }

        stop.store(true, Ordering::Relaxed);
        renamer.await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn blocking_fifo_open_does_not_block_concurrent_rename() {
        let (directory, fs) = getattr_test_fs("fifo-nonblocking-rename");
        let fs = Arc::new(fs);
        let uid = Uid::current().as_raw();
        let gid = Gid::current().as_raw();

        let fifo_ino = fs
            .mknod(1, "pipe".into(), libc::S_IFIFO | 0o600, 0, 0, uid, gid)
            .await
            .unwrap()
            .stat
            .ino
            .0;
        std::fs::write(directory.join("src"), b"data").unwrap();
        let _src = fs.lookup(1, "src".into()).await.unwrap();

        let reader = tokio::spawn({
            let fs = fs.clone();
            async move { fs.open(fifo_ino, libc::O_RDONLY).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fs.rename(1, "src".into(), 1, "dst".into(), 0),
        )
        .await
        .expect("blocking FIFO open must not block concurrent rename")
        .unwrap();
        assert!(!reader.is_finished());

        let writer = fs.open(fifo_ino, libc::O_WRONLY).await.unwrap();
        let reader_open = tokio::time::timeout(std::time::Duration::from_secs(2), reader)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        fs.release(fifo_ino, reader_open.fh, 0, None, false)
            .await
            .unwrap();
        fs.release(fifo_ino, writer.fh, 0, None, false)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn rename_hard_link_noop_preserves_surviving_path() {
        let (directory, fs) = getattr_test_fs("rename-hardlink-noop");
        std::fs::write(directory.join("a"), b"payload").unwrap();
        std::fs::hard_link(directory.join("a"), directory.join("b")).unwrap();

        let a = fs.lookup(1, "a".into()).await.unwrap();
        let b = fs.lookup(1, "b".into()).await.unwrap();
        assert_eq!(a.stat.ino, b.stat.ino);
        let ino = a.stat.ino.0;

        // POSIX rename of two hard links to the same inode is a no-op; both links remain live.
        fs.rename(1, "a".into(), 1, "b".into(), 0).await.unwrap();
        fs.unlink(1, "b".into()).await.unwrap();

        let attr = fs.getattr(ino, None).await.unwrap().attr;
        assert_eq!(attr.ino.0, ino);
        assert_eq!(attr.size, 7);
        assert_eq!(attr.nlink, 1);

        let opened = fs.open(ino, libc::O_RDONLY).await.unwrap();
        let data = fs.read(ino, opened.fh, 0, 16, 0, None).await.unwrap();
        assert_eq!(data.data, b"payload");
        fs.release(ino, opened.fh, 0, None, false).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn rename_directory_updates_cached_descendant_paths() {
        let (directory, fs) = getattr_test_fs("rename-dir-descendants");
        std::fs::create_dir(directory.join("dir1")).unwrap();
        std::fs::write(directory.join("dir1/child"), b"hello").unwrap();

        let dir1 = fs.lookup(1, "dir1".into()).await.unwrap();
        let child = fs.lookup(dir1.stat.ino.0, "child".into()).await.unwrap();

        fs.rename(1, "dir1".into(), 1, "dir2".into(), 0)
            .await
            .unwrap();

        let attr = fs.getattr(child.stat.ino.0, None).await.unwrap().attr;
        assert_eq!(attr.size, 5);
        let opened = fs.open(child.stat.ino.0, libc::O_RDONLY).await.unwrap();
        let data = fs
            .read(child.stat.ino.0, opened.fh, 0, 16, 0, None)
            .await
            .unwrap();
        assert_eq!(data.data, b"hello");
        fs.release(child.stat.ino.0, opened.fh, 0, None, false)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn rename_exchange_directories_updates_cached_descendant_paths() {
        let (directory, fs) = getattr_test_fs("rename-exchange-dir-descendants");
        for (name, content) in [("left", b"A"), ("right", b"B")] {
            std::fs::create_dir_all(directory.join(name).join("nested")).unwrap();
            std::fs::write(directory.join(name).join("nested/marker"), content).unwrap();
        }

        let left = fs.lookup(1, "left".into()).await.unwrap();
        let right = fs.lookup(1, "right".into()).await.unwrap();
        let left_nested = fs.lookup(left.stat.ino.0, "nested".into()).await.unwrap();
        let right_nested = fs.lookup(right.stat.ino.0, "nested".into()).await.unwrap();

        fs.rename(1, "left".into(), 1, "right".into(), libc::RENAME_EXCHANGE)
            .await
            .unwrap();

        assert_eq!(
            std::fs::read(directory.join("right/nested/marker")).unwrap(),
            b"A"
        );
        for (parent, nested, content) in
            [(&left, &left_nested, b"A"), (&right, &right_nested, b"B")]
        {
            let again = fs.lookup(parent.stat.ino.0, "nested".into()).await.unwrap();
            assert_eq!(again.stat.ino.0, nested.stat.ino.0);
            let marker = fs.lookup(nested.stat.ino.0, "marker".into()).await.unwrap();
            let opened = fs.open(marker.stat.ino.0, libc::O_RDONLY).await.unwrap();
            let data = fs
                .read(marker.stat.ino.0, opened.fh, 0, 16, 0, None)
                .await
                .unwrap();
            assert_eq!(data.data, content);
            fs.release(marker.stat.ino.0, opened.fh, 0, None, false)
                .await
                .unwrap();
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn rename_exchange_files_keeps_cached_inodes_openable() {
        let (directory, fs) = getattr_test_fs("rename-exchange-files");
        std::fs::write(directory.join("src"), b"src").unwrap();
        std::fs::write(directory.join("dest"), b"dest").unwrap();

        let src = fs.lookup(1, "src".into()).await.unwrap();
        let dest = fs.lookup(1, "dest".into()).await.unwrap();

        fs.rename(1, "src".into(), 1, "dest".into(), libc::RENAME_EXCHANGE)
            .await
            .unwrap();

        // Each cached inode keeps its own content under the other name.
        for (name, entry, content) in [
            ("dest", &src, b"src".as_slice()),
            ("src", &dest, b"dest".as_slice()),
        ] {
            let again = fs.lookup(1, name.into()).await.unwrap();
            assert_eq!(again.stat.ino.0, entry.stat.ino.0);
            let opened = fs.open(entry.stat.ino.0, libc::O_RDONLY).await.unwrap();
            let data = fs
                .read(entry.stat.ino.0, opened.fh, 0, 16, 0, None)
                .await
                .unwrap();
            assert_eq!(data.data, content);
            fs.release(entry.stat.ino.0, opened.fh, 0, None, false)
                .await
                .unwrap();
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn fallback_retired_eviction_preserves_live_reused_generation() {
        let mut map = test_inode_map();

        // Create -> unlink -> reuse -> FORGET on key (1, 30) produces a live reused generation.
        let (_, g1) = map.register_entry(make_entry(
            None,
            1,
            30,
            FileType::RegularFile,
            "/mnt/old",
            BackingIdentity::None,
            true,
        ));
        map.mark_path_removed(30, "/mnt/old", true);
        map.decrease_ref(30, 1);
        let (_, g2) = map.register_entry(make_entry(
            None,
            1,
            30,
            FileType::RegularFile,
            "/mnt/reused",
            BackingIdentity::None,
            true,
        ));
        assert_ne!(g2, g1);
        map.decrease_ref(30, 1);

        // Retiring > MAX_RETIRED_FALLBACK_GENERATIONS unrelated dead inodes must evict retired
        // entries first and preserve the live reused generation for (1, 30).
        for dead_ino in 1_000..(1_000 + MAX_RETIRED_FALLBACK_GENERATIONS as u64 + 128) {
            map.retire_fallback_generation(1, dead_ino, None);
        }
        let (_, g2_reloaded) = map.register_entry(make_entry(
            None,
            1,
            30,
            FileType::RegularFile,
            "/mnt/reused",
            BackingIdentity::None,
            false,
        ));
        assert_eq!(g2_reloaded, g2);
    }

    #[tokio::test]
    async fn setattr_unlinked_and_overwritten_open_files_uses_descriptor() {
        let (directory, fs) = getattr_test_fs("setattr-fd");
        let file = fs
            .create(
                1,
                "tmp".into(),
                0o644,
                0,
                libc::O_CREAT | libc::O_RDWR,
                Uid::current().as_raw(),
                Gid::current().as_raw(),
            )
            .await
            .unwrap();
        let ino = file.attr.ino.0;
        fs.write(ino, file.fh, 0, b"hello world".to_vec(), 0, 0, None)
            .await
            .unwrap();
        fs.unlink(1, "tmp".into()).await.unwrap();

        // ftruncate via fh on an unlinked open file succeeds.
        let truncated = fs
            .setattr(
                ino,
                None,
                None,
                None,
                Some(5),
                None,
                None,
                None,
                Some(file.fh),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .attr;
        assert_eq!(truncated.ino.0, ino);
        assert_eq!(truncated.size, 5);
        assert_eq!(truncated.nlink, 0);
        let content = fs.read(ino, file.fh, 0, 16, 0, None).await.unwrap().data;
        assert_eq!(content, b"hello");

        // fchmod and futimens arrive without fh on Linux FUSE and fall back to the open fd.
        let target_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let updated = fs
            .setattr(
                ino,
                Some(0o600),
                None,
                None,
                None,
                None,
                Some(TimeOrNow::SpecificTime(target_mtime)),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .attr;
        assert_eq!(updated.perm, 0o600);
        assert_eq!(updated.mtime, target_mtime);
        assert_eq!(updated.nlink, 0);

        // SETATTR fault injection still matches the saved visible path of the unlinked file.
        let visible_tmp = fs.rebuild_path(directory.join("tmp")).unwrap();
        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault",
                "path": visible_tmp,
                "methods": ["SETATTR"],
                "percent": 100,
                "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        fs.enable_injection();
        assert!(matches!(
            fs.setattr(
                ino,
                Some(0o640),
                None,
                None,
                None,
                None,
                None,
                None,
                Some(file.fh),
                None,
                None,
                None,
                None,
            )
            .await,
            Err(Error::Sys(Errno::EIO))
        ));
        *fs.injector.write().await = MultiInjector::build(Vec::new()).unwrap();

        fs.release(ino, file.fh, 0, None, false).await.unwrap();
        let closed_err = fs
            .setattr(
                ino,
                Some(0o600),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(libc::c_int::from(closed_err), libc::ENOENT);

        // Rename-overwritten open file truncates the old inode, leaving the replacement intact.
        std::fs::write(directory.join("src"), b"replacement").unwrap();
        std::fs::write(directory.join("dst"), b"old content").unwrap();
        let dst = fs.lookup(1, "dst".into()).await.unwrap().stat;
        let dst_fh = fs.open(dst.ino.0, libc::O_RDWR).await.unwrap().fh;
        fs.rename(1, "src".into(), 1, "dst".into(), 0)
            .await
            .unwrap();
        let old_truncated = fs
            .setattr(
                dst.ino.0,
                None,
                None,
                None,
                Some(3),
                None,
                None,
                None,
                Some(dst_fh),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .attr;
        assert_eq!(old_truncated.size, 3);
        assert_eq!(old_truncated.nlink, 0);
        assert_eq!(
            std::fs::read(directory.join("dst")).unwrap(),
            b"replacement"
        );
        fs.release(dst.ino.0, dst_fh, 0, None, false).await.unwrap();

        // Live path truncate(fh=None) succeeds even when a read-only fd is open on the same file.
        let live = fs.lookup(1, "dst".into()).await.unwrap().stat;
        let ro_fh = fs.open(live.ino.0, libc::O_RDONLY).await.unwrap().fh;
        let live_truncated = fs
            .setattr(
                live.ino.0,
                None,
                None,
                None,
                Some(4),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .attr;
        assert_eq!(live_truncated.size, 4);
        assert_eq!(std::fs::read(directory.join("dst")).unwrap(), b"repl");
        fs.release(live.ino.0, ro_fh, 0, None, false).await.unwrap();

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn unlinked_open_directory_supports_getattr_setattr_fsyncdir_and_statfs() {
        let (directory, fs) = getattr_test_fs("unlinked-dir");
        let created = fs
            .mkdir(
                1,
                "dir".into(),
                0o755,
                0,
                Uid::current().as_raw(),
                Gid::current().as_raw(),
            )
            .await
            .unwrap();
        let dir_ino = created.stat.ino.0;
        let dir_fh = fs
            .opendir(dir_ino, libc::O_RDONLY | libc::O_DIRECTORY)
            .await
            .unwrap()
            .fh;
        fs.rmdir(1, "dir".into()).await.unwrap();

        for fh in [Some(dir_fh), None] {
            let attr = fs.getattr(dir_ino, fh).await.unwrap().attr;
            assert_eq!(attr.ino.0, dir_ino);
            assert_eq!(attr.kind, FileType::Directory);
            assert_eq!(attr.nlink, 0);
        }

        let chmoded = fs
            .setattr(
                dir_ino,
                Some(0o700),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .attr;
        assert_eq!(chmoded.perm, 0o700);
        assert_eq!(chmoded.nlink, 0);

        fs.fsyncdir(dir_ino, dir_fh, false).await.unwrap();
        fs.statfs(dir_ino).await.unwrap();

        // Operations inside a removed directory return ENOENT rather than EFAULT.
        let child_err = fs.lookup(dir_ino, "child".into()).await.unwrap_err();
        assert_eq!(libc::c_int::from(child_err), libc::ENOENT);

        // FSYNCDIR fault injection still fires for the removed open directory.
        let visible_dir = fs.rebuild_path(directory.join("dir")).unwrap();
        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault",
                "path": visible_dir,
                "methods": ["FSYNCDIR"],
                "percent": 100,
                "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        fs.enable_injection();
        assert!(matches!(
            fs.fsyncdir(dir_ino, dir_fh, false).await,
            Err(Error::Sys(Errno::EIO))
        ));

        fs.releasedir(dir_ino, dir_fh, 0).await.unwrap();
        let stale_fh_err = fs.fsyncdir(dir_ino, dir_fh, false).await.unwrap_err();
        assert_eq!(libc::c_int::from(stale_fh_err), libc::EBADF);

        // statfs also succeeds for unknown/forgotten inodes instead of returning EFAULT.
        *fs.injector.write().await = MultiInjector::build(Vec::new()).unwrap();
        fs.statfs(999_999).await.unwrap();

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn xattr_empty_value_and_unlinked_open_file() {
        let (directory, fs) = getattr_test_fs("xattr-fd");
        let file = fs
            .create(
                1,
                "file".into(),
                0o600,
                0,
                libc::O_CREAT | libc::O_RDWR,
                Uid::current().as_raw(),
                Gid::current().as_raw(),
            )
            .await
            .unwrap();
        let ino = file.attr.ino.0;

        // Setting an empty xattr value must never panic or turn into EFAULT.
        match fs
            .setxattr(ino, OsString::from("user.empty"), Vec::new(), 0, 0)
            .await
        {
            Ok(()) => {
                assert!(matches!(
                    fs.getxattr(ino, OsString::from("user.empty"), 0)
                        .await
                        .unwrap(),
                    Xattr::Size { size: 0 }
                ));
                assert!(matches!(
                    fs.getxattr(ino, OsString::from("user.empty"), 16)
                        .await
                        .unwrap(),
                    Xattr::Data { data } if data.is_empty()
                ));

                fs.setxattr(ino, OsString::from("user.key"), b"val".to_vec(), 0, 0)
                    .await
                    .unwrap();
                let listed = fs.listxattr(ino, 256).await.unwrap();
                let Xattr::Data { data: listed_bytes } = listed else {
                    panic!("expected Xattr::Data");
                };
                assert!(listed_bytes.len() < 256);
                let names: Vec<&[u8]> = listed_bytes
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .collect();
                assert!(names.contains(&b"user.empty".as_slice()));
                assert!(names.contains(&b"user.key".as_slice()));

                // Unlink while open: xattr ops fall back to f*xattr on the open descriptor.
                fs.unlink(1, "file".into()).await.unwrap();
                assert!(matches!(
                    fs.getxattr(ino, OsString::from("user.key"), 16)
                        .await
                        .unwrap(),
                    Xattr::Data { data } if data == b"val"
                ));
                fs.setxattr(ino, OsString::from("user.unlinked"), Vec::new(), 0, 0)
                    .await
                    .unwrap();
                let unlinked_list = fs.listxattr(ino, 256).await.unwrap();
                let Xattr::Data {
                    data: unlinked_bytes,
                } = unlinked_list
                else {
                    panic!("expected Xattr::Data");
                };
                let unlinked_names: Vec<&[u8]> = unlinked_bytes
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .collect();
                assert!(unlinked_names.contains(&b"user.unlinked".as_slice()));
                fs.removexattr(ino, OsString::from("user.key"))
                    .await
                    .unwrap();
                assert!(matches!(
                    fs.getxattr(ino, OsString::from("user.key"), 16).await,
                    Err(Error::Sys(Errno::ENODATA))
                ));
            }
            Err(Error::Sys(Errno::EOPNOTSUPP)) => {}
            Err(err) => {
                let debug = format!("{:?}", err);
                panic!(
                    "unexpected setxattr error: {} ({})",
                    debug,
                    libc::c_int::from(err)
                );
            }
        }

        fs.release(ino, file.fh, 0, None, false).await.unwrap();
        let _ = fs.unlink(1, "file".into()).await;
        let missing_err = fs
            .getxattr(ino, OsString::from("user.empty"), 16)
            .await
            .unwrap_err();
        assert_eq!(libc::c_int::from(missing_err), libc::ENOENT);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn backing_side_unlink_falls_back_to_open_descriptor_for_setattr_and_xattr() {
        let (directory, fs) = getattr_test_fs("backing-unlink");
        let file = fs
            .create(
                1,
                "file".into(),
                0o644,
                0,
                libc::O_CREAT | libc::O_RDWR,
                Uid::current().as_raw(),
                Gid::current().as_raw(),
            )
            .await
            .unwrap();
        let ino = file.attr.ino.0;
        let xattr_supported = match fs
            .setxattr(ino, OsString::from("user.k"), b"v1".to_vec(), 0, 0)
            .await
        {
            Ok(()) => true,
            Err(Error::Sys(Errno::EOPNOTSUPP)) => false,
            Err(err) => panic!("unexpected setxattr error: {:?}", err),
        };

        // Bypass HookFs::unlink and delete the backing file directly.
        std::fs::remove_file(directory.join("file")).unwrap();

        let attr = fs
            .setattr(
                ino,
                Some(0o600),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .attr;
        assert_eq!(attr.perm, 0o600);
        assert_eq!(attr.nlink, 0);

        if xattr_supported {
            assert!(matches!(
                fs.getxattr(ino, OsString::from("user.k"), 16)
                    .await
                    .unwrap(),
                Xattr::Data { data } if data == b"v1"
            ));
            fs.setxattr(ino, OsString::from("user.k2"), b"v2".to_vec(), 0, 0)
                .await
                .unwrap();
            let listed = fs.listxattr(ino, 256).await.unwrap();
            let Xattr::Data { data: listed_bytes } = listed else {
                panic!("expected Xattr::Data");
            };
            let names: Vec<&[u8]> = listed_bytes
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .collect();
            assert!(names.contains(&b"user.k".as_slice()));
            assert!(names.contains(&b"user.k2".as_slice()));
            fs.removexattr(ino, OsString::from("user.k")).await.unwrap();
            assert!(matches!(
                fs.getxattr(ino, OsString::from("user.k"), 16).await,
                Err(Error::Sys(Errno::ENODATA))
            ));
        }

        fs.release(ino, file.fh, 0, None, false).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }
}
