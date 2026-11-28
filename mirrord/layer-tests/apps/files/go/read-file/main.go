// Reads a file in the ways that a Go program reads a file, and checks that each read returns the
// part of the content that it should: `Read` in small chunks to the end of the file, `ReadAt`, and
// `Read` after a `Seek` from the start, from the current offset and from the end:
// `read-file <path> <content>`.
package main

import (
	"bytes"
	"flag"
	"io"
	"log"
	"os"
)

func main() {
	flag.Parse()
	if flag.NArg() != 2 {
		log.Fatal("usage: read-file <path> <content>")
	}
	expected := []byte(flag.Arg(1))
	file, err := os.Open(flag.Arg(0))
	if err != nil {
		log.Fatal(err)
	}

	var content []byte
	chunk := make([]byte, 7)
	for {
		count, err := file.Read(chunk)
		content = append(content, chunk[:count]...)
		if err == io.EOF {
			break
		}
		if err != nil {
			log.Fatalf("read: %v", err)
		}
	}
	expect("the reads in chunks to the end", content, expected)

	buffer := make([]byte, len(expected)-3)
	if _, err := file.ReadAt(buffer, 3); err != nil {
		log.Fatalf("pread: %v", err)
	}
	expect("pread from offset 3", buffer, expected[3:])

	if _, err := file.Seek(2, io.SeekStart); err != nil {
		log.Fatalf("lseek: %v", err)
	}
	if offset, err := file.Seek(1, io.SeekCurrent); err != nil || offset != 3 {
		log.Fatalf("lseek from the current offset: %d, %v", offset, err)
	}
	two := make([]byte, 2)
	if _, err := io.ReadFull(file, two); err != nil {
		log.Fatalf("read after lseek: %v", err)
	}
	expect("read after lseek", two, expected[3:5])

	if _, err := file.Seek(-4, io.SeekEnd); err != nil {
		log.Fatalf("lseek from the end: %v", err)
	}
	rest, err := io.ReadAll(file)
	if err != nil {
		log.Fatalf("read after lseek from the end: %v", err)
	}
	expect("read after lseek from the end", rest, expected[len(expected)-4:])
}

// Fails the program if `got` isn't `want`.
func expect(what string, got, want []byte) {
	if !bytes.Equal(got, want) {
		log.Fatalf("%s: got %q, want %q", what, got, want)
	}
}
