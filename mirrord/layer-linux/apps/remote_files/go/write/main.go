// Checks writes to remote files in the Go runtime's own ways: File.Write, File.WriteString and
// File.WriteAt, holes, a 1 MiB write, File.Truncate that shrinks and grows a file, O_APPEND, and
// os.WriteFile of an existing file. The check compares the backing files with what it wrote.
//
// The program runs under the seccomp layer, where the files under /remote are remote, and it reads
// and writes their backing files directly, in the directory that REMOTE_BACKING names. A failed
// check ends the program with its message on stderr and the exit code 1, from log.Fatalf.
package main

import (
	"bytes"
	"encoding/binary"
	"fmt"
	"io"
	"log"
	"math/rand/v2"
	"os"
	"time"
)

const (
	rfRoot         = "/remote"
	watchdogPeriod = 60 * time.Second
)

// rfBacking is the backing directory, the local directory that holds the remote files.
var rfBacking = os.Getenv("REMOTE_BACKING")

func rfPath(rel string) string   { return rfRoot + "/" + rel }
func rfBack(rel string) string   { return rfBacking + "/" + rel }
func rfFresh(name string) string { return fmt.Sprintf("data/rfgo-%d-%s", os.Getpid(), name) }

// check ends the program with the message of format and args, from log.Fatalf, unless cond holds.
func check(cond bool, format string, args ...any) {
	if !cond {
		log.Fatalf(format, args...)
	}
}

func main() {
	go func() {
		time.Sleep(watchdogPeriod)
		log.Fatal("watchdog timeout, the test program hung")
	}()
	if rfBacking == "" {
		log.Fatal("REMOTE_BACKING isn't set")
	}

	rel := rfFresh("write.txt")
	f, err := os.OpenFile(rfPath(rel), os.O_RDWR|os.O_CREATE|os.O_EXCL, 0o644)
	if err != nil {
		log.Fatalf("os.OpenFile(O_CREATE|O_EXCL): %v", err)
	}
	_, err1 := f.Write([]byte("hello "))
	_, err2 := f.WriteString("world\n")
	_, err3 := f.WriteAt([]byte("HELLO"), 0)
	check(err1 == nil && err2 == nil && err3 == nil, "Write, WriteString, WriteAt")
	expectBacking("Write/WriteString/WriteAt", rel, []byte("HELLO world\n"))
	_, err = f.WriteAt([]byte("X"), 20)
	check(err == nil, "WriteAt past EOF")
	expectBacking("a hole of zeros", rel, []byte("HELLO world\n\x00\x00\x00\x00\x00\x00\x00\x00X"))
	big := genData(1<<20+13, 2)
	f.Seek(0, io.SeekStart)
	_, err = f.Write(big)
	check(err == nil, "a 1 MiB write")
	expectBacking("a 1 MiB write", rel, big)
	check(f.Truncate(5000) == nil, "Truncate(5000)")
	expectBacking("Truncate shrink", rel, big[:5000])
	check(f.Truncate(6000) == nil, "Truncate(6000)")
	expectBacking("Truncate grow", rel, append(append([]byte{}, big[:5000]...), make([]byte, 1000)...))
	st, err := f.Stat()
	check(err == nil && st.Size() == 6000, "Stat after Truncate: size %d", st.Size())
	f.Close()

	arel := rfFresh("append.txt")
	writeBacking(arel, []byte("abc"))
	a, err := os.OpenFile(rfPath(arel), os.O_WRONLY|os.O_APPEND, 0)
	check(err == nil, "os.OpenFile(O_APPEND): %v", err)
	a.Seek(0, io.SeekStart)
	_, err = a.Write([]byte("def"))
	a.Close()
	check(err == nil, "Write on O_APPEND")
	expectBacking("O_APPEND", arel, []byte("abcdef"))
	check(os.WriteFile(rfPath(arel), []byte("replaced"), 0o644) == nil, "os.WriteFile of an existing file (O_TRUNC)")
	expectBacking("os.WriteFile", arel, []byte("replaced"))
}

// genData returns n pseudo-random bytes, which differ by seed and by process.
func genData(n int, seed uint64) []byte {
	var key [32]byte
	binary.LittleEndian.PutUint64(key[:], seed)
	binary.LittleEndian.PutUint64(key[8:], uint64(os.Getpid()))
	data := make([]byte, n)
	rand.NewChaCha8(key).Read(data)
	return data
}

func expectBacking(what, rel string, want []byte) {
	data, err := os.ReadFile(rfBack(rel))
	check(err == nil && bytes.Equal(data, want), "%s: the backing file has %d bytes (expected %d), equal %v, err %v",
		what, len(data), len(want), bytes.Equal(data, want), err)
}

func writeBacking(rel string, data []byte) {
	if err := os.WriteFile(rfBack(rel), data, 0o644); err != nil {
		log.Fatalf("write the backing file %s: %v", rfBack(rel), err)
	}
}
