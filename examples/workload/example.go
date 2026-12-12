// Copyright 2020 Chaos Mesh Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// See the License for the specific language governing permissions and
// limitations under the License.

package main

import (
	"context"
	"fmt"
	"io"
	"log"
	"os"
	"os/signal"
	"syscall"
	"time"
)

const (
	ioPath     = "/mnt/toda-example/io.txt"
	mappedPath = "/mnt/toda-example/mapped.txt"
	payload    = "hello from toda"
)

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := run(ctx); err != nil {
		log.Fatal(err)
	}
}

func run(ctx context.Context) error {
	if err := os.WriteFile(ioPath, []byte(payload), 0644); err != nil {
		return err
	}
	f, err := os.OpenFile(mappedPath, os.O_CREATE|os.O_RDWR, 0644)
	if err != nil {
		return err
	}
	defer f.Close()
	if err := f.Truncate(int64(os.Getpagesize())); err != nil {
		return err
	}
	mapped, err := syscall.Mmap(int(f.Fd()), 0, os.Getpagesize(), syscall.PROT_READ|syscall.PROT_WRITE, syscall.MAP_SHARED)
	if err != nil {
		return fmt.Errorf("mmap %s: %w", mappedPath, err)
	}
	defer syscall.Munmap(mapped)

	ticker := time.NewTicker(time.Second)
	defer ticker.Stop()
	for tick := 0; ; tick++ {
		if err := checkIO(); err != nil {
			log.Printf("io.txt: %v", err)
		}
		want := '0' + byte(tick%10)
		mapped[0] = want
		var got [1]byte
		if _, err := f.ReadAt(got[:], 0); err != nil {
			log.Printf("mapped.txt: %v", err)
		} else if got[0] != want {
			log.Printf("mapped.txt mismatch: mmap wrote %q, fd read %q", want, got[0])
		} else {
			log.Printf("mapped.txt ok: mmap wrote %q, fd read %q", want, got[0])
		}
		select {
		case <-ctx.Done():
			return nil
		case <-ticker.C:
		}
	}
}

func checkIO() error {
	if err := os.WriteFile(ioPath, []byte(payload), 0644); err != nil {
		return err
	}
	start := time.Now()
	f, err := os.Open(ioPath)
	openTime := time.Since(start)
	if err != nil {
		return err
	}
	defer f.Close()
	data, err := io.ReadAll(f)
	if err != nil {
		return err
	}
	info, err := f.Stat()
	if err != nil {
		return err
	}
	log.Printf("io.txt open=%s read=%q mtime=%s", openTime, data, info.ModTime().UTC().Format(time.RFC3339Nano))
	return nil
}
