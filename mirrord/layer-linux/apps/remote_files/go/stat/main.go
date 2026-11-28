// Checks that File.Stat and syscall.Fstat of a remote descriptor return what os.Stat and
// syscall.Stat of its path return, for files and directories, and that F_GETFL returns the access
// mode and O_APPEND of each open.
//
// The program takes the path of a remote regular file of 1234 bytes with the mode 0640, and the
// path of a remote directory, which the test serves with the same metadata to the stats of their
// paths and of their descriptors. A failed check ends the program with its message on stderr and
// the exit code 1, from log.Fatalf.
package main

import (
	"flag"
	"log"
	"os"
	"syscall"
)

func main() {
	flag.Parse()
	if flag.NArg() != 2 {
		log.Fatal("usage: stat <file> <dir>")
	}
	path, dir := flag.Arg(0), flag.Arg(1)

	f, err := os.Open(path)
	if err != nil {
		log.Fatalf("os.Open: %v", err)
	}
	statBoth("file", path, f)
	st, err := f.Stat()
	if err != nil {
		log.Fatalf("File.Stat: %v", err)
	}
	if !st.Mode().IsRegular() || st.Mode().Perm() != 0o640 || st.Size() != 1234 {
		log.Fatalf("File.Stat should return a regular file of 1234 bytes with the mode 0640, and returns the mode %v and the size %d",
			st.Mode(), st.Size())
	}
	f.Close()

	d, err := os.Open(dir)
	if err != nil {
		log.Fatalf("os.Open(%s): %v", dir, err)
	}
	statBoth("directory", dir, d)
	d.Close()

	modes := []struct {
		flags int
		name  string
	}{
		{os.O_RDONLY, "O_RDONLY"}, {os.O_WRONLY, "O_WRONLY"}, {os.O_RDWR, "O_RDWR"},
		{os.O_WRONLY | os.O_APPEND, "O_WRONLY|O_APPEND"},
	}
	for _, m := range modes {
		f, err := os.OpenFile(path, m.flags, 0)
		if err != nil {
			log.Fatalf("os.OpenFile(%s): %v", m.name, err)
		}
		fl, _, errno := syscall.Syscall(syscall.SYS_FCNTL, f.Fd(), syscall.F_GETFL, 0)
		if errno != 0 || int(fl)&(syscall.O_ACCMODE|syscall.O_APPEND) != m.flags {
			log.Fatalf("F_GETFL of %s should return the flags of the open, and returns %#x (%v)", m.name, fl, errno)
		}
		f.Close()
	}
}

// statBoth checks that syscall.Fstat and File.Stat of f, a kind of descriptor, return what
// syscall.Stat and os.Stat of its path return.
func statBoth(kind, path string, f *os.File) {
	var want, got syscall.Stat_t
	if err := syscall.Stat(path, &want); err != nil {
		log.Fatalf("%s: stat(%s): %v", kind, path, err)
	}
	if err := syscall.Fstat(int(f.Fd()), &got); err != nil {
		log.Fatalf("%s: fstat: %v", kind, err)
	}
	if got.Size != want.Size || got.Mode != want.Mode || got.Ino != want.Ino || got.Dev != want.Dev ||
		got.Nlink != want.Nlink || got.Uid != want.Uid || got.Gid != want.Gid || got.Mtim != want.Mtim {
		log.Fatalf("%s: syscall.Fstat should match stat of the path: size %d/%d mode %o/%o ino %d/%d mtime %v/%v",
			kind, got.Size, want.Size, got.Mode, want.Mode, got.Ino, want.Ino, got.Mtim, want.Mtim)
	}
	fi, err := f.Stat()
	pi, perr := os.Stat(path)
	if err != nil || perr != nil {
		log.Fatalf("%s: File.Stat %v, os.Stat %v", kind, err, perr)
	}
	if fi.Size() != pi.Size() || fi.Mode() != pi.Mode() || !fi.ModTime().Equal(pi.ModTime()) || fi.IsDir() != pi.IsDir() {
		log.Fatalf("%s: File.Stat should match os.Stat: size %d/%d, mode %v/%v, dir %v/%v",
			kind, fi.Size(), pi.Size(), fi.Mode(), pi.Mode(), fi.IsDir(), pi.IsDir())
	}
}
