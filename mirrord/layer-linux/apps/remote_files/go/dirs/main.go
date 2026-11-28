// Checks listings of a remote directory in the Go runtime's own ways: File.ReadDir,
// File.Readdirnames in batches, os.ReadDir and fs.WalkDir, and os.Root's opens, creates, Lstat,
// Mkdir and Remove relative to the directory.
//
// The program runs under the seccomp layer, where the files under /remote are remote, and it reads
// and writes their backing files directly, in the directory that REMOTE_BACKING names. A failed
// check ends the program with its message on stderr and the exit code 1, from log.Fatalf.
package main

import (
	"bytes"
	"fmt"
	"io"
	"io/fs"
	"log"
	"os"
	"sort"
	"strings"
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

	drel := rfFresh("dir")
	if err := os.Mkdir(rfBack(drel), 0o755); err != nil {
		log.Fatalf("mkdir %s: %v", rfBack(drel), err)
	}
	var want []string
	for i := 0; i < 300; i++ {
		name := fmt.Sprintf("f-%03d", i)
		os.WriteFile(rfBack(drel+"/"+name), []byte(name+"\n"), 0o644)
		want = append(want, name)
	}
	for _, sub := range []string{"sub-a", "sub-b"} {
		os.Mkdir(rfBack(drel+"/"+sub), 0o755)
		want = append(want, sub)
	}
	os.Symlink("f-000", rfBack(drel+"/link"))
	want = append(want, "link")
	sort.Strings(want)
	wantJoined := strings.Join(want, ",")

	f, err := os.Open(rfPath(drel))
	check(err == nil, "os.Open(dir): %v", err)
	entries, err := f.ReadDir(-1)
	var names []string
	badType := 0
	for _, e := range entries {
		names = append(names, e.Name())
		isDir := strings.HasPrefix(e.Name(), "sub-")
		isLink := e.Name() == "link"
		if e.IsDir() != isDir || (e.Type()&fs.ModeSymlink != 0) != isLink {
			badType++
		}
	}
	sort.Strings(names)
	check(err == nil && strings.Join(names, ",") == wantJoined && badType == 0,
		"File.ReadDir(-1): %d entries (expected %d), %d with a wrong type, err %v", len(names), len(want), badType, err)
	f.Close()

	f, _ = os.Open(rfPath(drel))
	names = nil
	batches := 0
	for {
		batch, err := f.Readdirnames(7)
		names = append(names, batch...)
		if err == io.EOF {
			break
		}
		batches++
		if err != nil {
			log.Fatalf("Readdirnames: %v", err)
		}
	}
	f.Close()
	sort.Strings(names)
	check(strings.Join(names, ",") == wantJoined && batches > 40, "Readdirnames(7): %d names in %d batches", len(names), batches)

	listed, err := os.ReadDir(rfPath(drel))
	check(err == nil && len(listed) == len(want), "os.ReadDir: %d entries, err %v", len(listed), err)

	root, err := os.OpenRoot(rfPath(drel))
	check(err == nil, "os.OpenRoot: %v", err)
	g, err := root.Open("f-007")
	check(err == nil, "Root.Open(f-007): %v", err)
	data, _ := io.ReadAll(g)
	g.Close()
	check(string(data) == "f-007\n", "Root.Open(f-007) reads %q", data)
	g, err = root.Create("sub-a/new.txt")
	check(err == nil, "Root.Create(sub-a/new.txt): %v", err)
	g.WriteString("via os.Root\n")
	g.Close()
	expectBacking("Root.Create", drel+"/sub-a/new.txt", []byte("via os.Root\n"))
	st, err := root.Lstat("link")
	check(err == nil, "Root.Lstat(link): %v", err)
	check(st.Mode()&fs.ModeSymlink != 0, "Root.Lstat(link) is a symlink")
	check(root.Mkdir("made", 0o755) == nil, "Root.Mkdir(made)")
	st, err = os.Stat(rfBack(drel + "/made"))
	if err != nil {
		log.Fatalf("Root.Mkdir: the backing directory: %v", err)
	}
	check(st.IsDir(), "Root.Mkdir created the backing directory")
	check(root.Remove("made") == nil && root.Remove("sub-a/new.txt") == nil, "Root.Remove")
	root.Close()

	count := 0
	err = fs.WalkDir(os.DirFS(rfPath(drel)), ".", func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		count++
		return nil
	})
	// The walk visits ".", 300 files, 2 directories and the link.
	check(err == nil && count == 304, "fs.WalkDir: %d entries (expected 304), err %v", count, err)
}

func expectBacking(what, rel string, want []byte) {
	data, err := os.ReadFile(rfBack(rel))
	check(err == nil && bytes.Equal(data, want), "%s: the backing file has %d bytes (expected %d), equal %v, err %v",
		what, len(data), len(want), bytes.Equal(data, want), err)
}
