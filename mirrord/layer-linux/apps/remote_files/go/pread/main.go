// Checks File.ReadAt of a remote file, which reads at its offset, stops at EOF, and doesn't move
// the file's offset, even when it reads several MiB.
//
// The program takes the path of a remote file of <size> bytes, more than 2 MiB, in which the byte
// at each offset is the offset modulo 251, as the test serves it. A failed check ends the program
// with its message on stderr and the exit code 1, from log.Fatalf.
package main

import (
	"bytes"
	"flag"
	"io"
	"log"
	"os"
	"strconv"
)

func main() {
	flag.Parse()
	if flag.NArg() != 2 {
		log.Fatal("usage: pread <file> <size>")
	}
	path := flag.Arg(0)
	n, err := strconv.Atoi(flag.Arg(1))
	if err != nil {
		log.Fatalf("the size %q: %v", flag.Arg(1), err)
	}
	data := make([]byte, n)
	for offset := range data {
		data[offset] = byte(offset % 251)
	}
	f, err := os.Open(path)
	if err != nil {
		log.Fatalf("os.Open: %v", err)
	}
	defer f.Close()

	buf := make([]byte, n)
	m, err := f.ReadAt(buf[:1000], 50000)
	if m != 1000 || err != nil || !bytes.Equal(buf[:1000], data[50000:51000]) {
		log.Fatalf("ReadAt(1000 bytes at 50000) should read the file's content: %d bytes (%v)", m, err)
	}
	m, err = f.ReadAt(buf[:100], int64(n-10))
	if m != 10 || err != io.EOF || !bytes.Equal(buf[:10], data[n-10:]) {
		log.Fatalf("ReadAt across EOF should read 10 bytes and return io.EOF: %d bytes (%v)", m, err)
	}
	m, err = f.ReadAt(buf, 0)
	if m != n || err != nil || !bytes.Equal(buf, data) {
		log.Fatalf("ReadAt of the whole file should read the file's content: %d bytes (%v)", m, err)
	}
	pos, err := f.Seek(0, io.SeekCurrent)
	if err != nil || pos != 0 {
		log.Fatalf("ReadAt should not move the offset: %d (%v)", pos, err)
	}
}
