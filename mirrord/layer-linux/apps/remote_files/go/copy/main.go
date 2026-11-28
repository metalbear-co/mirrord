// Checks io.Copy between remote and local files, which the Go runtime makes with copy_file_range,
// from a remote file to a TCP socket, which it makes with sendfile, and from a pipe to a remote
// file.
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
	"net"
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

	const size = 300*1024 + 77
	data := genData(size, 4)
	rsrc := rfFresh("copy-src.bin")
	lsrc := fmt.Sprintf("rfgo-%d-copy-src.bin", os.Getpid()) // relative: local
	writeBacking(rsrc, data)
	if err := os.WriteFile(lsrc, data, 0o644); err != nil {
		log.Fatalf("copy: create the local source: %v", err)
	}
	cases := []struct {
		name     string
		src      string
		toRemote bool
	}{
		{"io.Copy remote -> local", rfPath(rsrc), false},
		{"io.Copy local -> remote", lsrc, true},
		{"io.Copy remote -> remote", rfPath(rsrc), true},
	}
	for i, c := range cases {
		drel := rfFresh(fmt.Sprintf("copy-dst-%d.bin", i))
		dst := fmt.Sprintf("rfgo-%d-copy-dst-%d.bin", os.Getpid(), i)
		if c.toRemote {
			dst = rfPath(drel)
		}
		in, err1 := os.Open(c.src)
		out, err2 := os.OpenFile(dst, os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o644)
		if err1 != nil || err2 != nil {
			log.Fatalf("%s: open: %v %v", c.name, err1, err2)
		}
		n, err := io.Copy(out, in)
		in.Close()
		out.Close()
		check(err == nil && n == size, "%s: %d bytes, err %v", c.name, n, err)
		if c.toRemote {
			expectBacking(c.name, drel, data)
		} else {
			got, err := os.ReadFile(dst)
			check(err == nil && bytes.Equal(got, data), "%s: the local copy matches", c.name)
			os.Remove(dst)
		}
	}

	// To a socket (sendfile in the Go runtime), a local TCP connection.
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	check(err == nil, "listen on 127.0.0.1:0: %v", err)
	received := make(chan []byte)
	go func() {
		conn, err := ln.Accept()
		if err != nil {
			received <- nil
			return
		}
		got, _ := io.ReadAll(conn)
		conn.Close()
		received <- got
	}()
	conn, err := net.Dial("tcp", ln.Addr().String())
	check(err == nil, "dial %v: %v", ln.Addr(), err)
	in, _ := os.Open(rfPath(rsrc))
	n, err := io.Copy(conn, in)
	in.Close()
	conn.Close()
	select {
	case got := <-received:
		check(err == nil && n == size && bytes.Equal(got, data), "io.Copy remote -> TCP socket: %d bytes sent, %d received, err %v",
			n, len(got), err)
	case <-time.After(10 * time.Second):
		log.Fatalf("io.Copy remote -> TCP socket: nothing received in 10 s")
	}
	ln.Close()

	// From a pipe.
	r, w, _ := os.Pipe()
	go func() {
		w.Write(data)
		w.Close()
	}()
	prel := rfFresh("copy-pipe.bin")
	out, err := os.OpenFile(rfPath(prel), os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o644)
	check(err == nil, "open: %v", err)
	n, err = io.Copy(out, r)
	out.Close()
	check(err == nil && n == size, "io.Copy pipe -> remote: %d bytes, err %v", n, err)
	expectBacking("io.Copy pipe -> remote", prel, data)
	r.Close()
	os.Remove(lsrc)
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
