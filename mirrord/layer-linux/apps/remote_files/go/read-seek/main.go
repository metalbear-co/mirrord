// Checks the reads of a remote file after File.Seek from the start, the offset and the end, and a
// read at EOF.
//
// The program takes the path of a remote file of <size> bytes, at least 25, in which the byte at
// each offset is the offset modulo 251, as the test serves it. A failed check ends the program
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
		log.Fatal("usage: read-seek <file> <size>")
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

	buf := make([]byte, 100)
	pos, err := f.Seek(10, io.SeekStart)
	m, _ := io.ReadFull(f, buf[:5])
	if err != nil || pos != 10 || m != 5 || !bytes.Equal(buf[:5], data[10:15]) {
		log.Fatalf("Seek(10, SeekStart) and Read should read at 10: %d, %d bytes (%v)", pos, m, err)
	}
	pos, err = f.Seek(5, io.SeekCurrent)
	m, _ = io.ReadFull(f, buf[:5])
	if err != nil || pos != 20 || m != 5 || !bytes.Equal(buf[:5], data[20:25]) {
		log.Fatalf("Seek(5, SeekCurrent) and Read should read at 20: %d, %d bytes (%v)", pos, m, err)
	}
	pos, err = f.Seek(-7, io.SeekEnd)
	m, _ = f.Read(buf)
	if err != nil || pos != int64(n-7) || m != 7 || !bytes.Equal(buf[:7], data[n-7:]) {
		log.Fatalf("Seek(-7, SeekEnd) and Read should read the last 7 bytes: %d, %d bytes (%v)", pos, m, err)
	}
	m, err = f.Read(buf)
	if m != 0 || err != io.EOF {
		log.Fatalf("Read at EOF should return io.EOF, and returns %d bytes (%v)", m, err)
	}
}
