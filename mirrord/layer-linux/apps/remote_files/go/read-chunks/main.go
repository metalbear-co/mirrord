// Checks reads of a remote file in the Go runtime's own ways: File.Read in chunks of a byte to
// 64 KiB to EOF, io.ReadAll and os.ReadFile.
//
// The program takes the path of a remote file of <size> bytes, in which the byte at each offset
// is the offset modulo 251, as the test serves it. A failed check ends the program with its
// message on stderr and the exit code 1, from log.Fatalf.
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
		log.Fatal("usage: read-chunks <file> <size>")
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

	sizes := []int{1, 7, 4096, 3, 65536, 1000}
	buf := make([]byte, 1<<16)
	var got []byte
	calls := 0
	for {
		c := sizes[calls%len(sizes)]
		m, err := f.Read(buf[:c])
		got = append(got, buf[:m]...)
		calls++
		if err == io.EOF {
			break
		}
		if err != nil {
			log.Fatalf("Read(%d) at %d: %v", c, len(got), err)
		}
	}
	if !bytes.Equal(got, data) {
		log.Fatalf("Read in chunks of 1 B to 64 KiB to EOF should read the file's content, and reads %d bytes in %d calls", len(got), calls)
	}

	if _, err := f.Seek(0, io.SeekStart); err != nil {
		log.Fatalf("Seek(0, SeekStart): %v", err)
	}
	all, err := io.ReadAll(f)
	if err != nil || !bytes.Equal(all, data) {
		log.Fatalf("io.ReadAll should read the file's content, and reads %d bytes (%v)", len(all), err)
	}
	whole, err := os.ReadFile(path)
	if err != nil || !bytes.Equal(whole, data) {
		log.Fatalf("os.ReadFile should read the file's content, and reads %d bytes (%v)", len(whole), err)
	}
}
