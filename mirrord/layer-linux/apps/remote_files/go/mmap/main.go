// Checks that a private mapping of a remote file, from syscall.Mmap, has the file's content and
// outlives the descriptor, and that a shared writable mapping, and a mapping of a directory, fail
// with ENODEV.
//
// The program takes the path of a remote file of <size> bytes, in which the byte at each offset
// is the offset modulo 251, as the test serves it, and the path of a remote directory. A failed
// check ends the program with its message on stderr and the exit code 1, from log.Fatalf.
package main

import (
	"bytes"
	"errors"
	"flag"
	"log"
	"os"
	"strconv"
	"syscall"
)

func main() {
	flag.Parse()
	if flag.NArg() != 3 {
		log.Fatal("usage: mmap <file> <size> <dir>")
	}
	path, dir := flag.Arg(0), flag.Arg(2)
	size, err := strconv.Atoi(flag.Arg(1))
	if err != nil {
		log.Fatalf("the size %q: %v", flag.Arg(1), err)
	}
	data := make([]byte, size)
	for offset := range data {
		data[offset] = byte(offset % 251)
	}

	f, err := os.Open(path)
	if err != nil {
		log.Fatalf("os.Open: %v", err)
	}
	m, err := syscall.Mmap(int(f.Fd()), 0, size, syscall.PROT_READ, syscall.MAP_PRIVATE)
	f.Close()
	if err != nil {
		log.Fatalf("syscall.Mmap(PROT_READ, MAP_PRIVATE): %v", err)
	}
	if !bytes.Equal(m, data) {
		log.Fatal("the mapping should have the file's content after the close")
	}
	syscall.Munmap(m)

	f, err = os.OpenFile(path, os.O_RDWR, 0)
	if err != nil {
		log.Fatalf("os.OpenFile(O_RDWR): %v", err)
	}
	_, err = syscall.Mmap(int(f.Fd()), 0, size, syscall.PROT_READ|syscall.PROT_WRITE, syscall.MAP_SHARED)
	f.Close()
	if !errors.Is(err, syscall.ENODEV) {
		log.Fatalf("syscall.Mmap(PROT_WRITE, MAP_SHARED) should fail with ENODEV, and gives %v", err)
	}

	d, err := os.Open(dir)
	if err != nil {
		log.Fatalf("os.Open(%s): %v", dir, err)
	}
	_, err = syscall.Mmap(int(d.Fd()), 0, 4096, syscall.PROT_READ, syscall.MAP_PRIVATE)
	d.Close()
	if !errors.Is(err, syscall.ENODEV) {
		log.Fatalf("syscall.Mmap of a directory should fail with ENODEV, and gives %v", err)
	}
}
