// Checks that File.Chmod, File.Chown to the program's own user and group, utimensat(fd, NULL) and
// File.Sync of a remote file work, and that File.Stat returns the new mode.
//
// The program takes the path of a remote file. The test records the changes that reach the
// remote, and answers the stats of the file with the changed metadata. A failed check ends the
// program with its message on stderr and the exit code 1, from log.Fatalf.
package main

import (
	"flag"
	"log"
	"os"
	"syscall"
	"unsafe"
)

func main() {
	flag.Parse()
	if flag.NArg() != 1 {
		log.Fatal("usage: meta <file>")
	}
	f, err := os.OpenFile(flag.Arg(0), os.O_RDWR, 0)
	if err != nil {
		log.Fatalf("os.OpenFile: %v", err)
	}
	defer f.Close()

	if err := f.Chmod(0o600); err != nil {
		log.Fatalf("File.Chmod(0600): %v", err)
	}
	st, err := f.Stat()
	if err != nil || st.Mode().Perm() != 0o600 {
		log.Fatalf("File.Stat should return the new mode, and returns %v (%v)", st, err)
	}
	if err := f.Chown(os.Getuid(), os.Getgid()); err != nil {
		log.Fatalf("File.Chown(self): %v", err)
	}
	ts := [2]syscall.Timespec{{Sec: 1000000000, Nsec: 500000000}, {Sec: 1100000000, Nsec: 250000000}}
	_, _, errno := syscall.Syscall6(syscall.SYS_UTIMENSAT, f.Fd(), 0, uintptr(unsafe.Pointer(&ts[0])), 0, 0, 0)
	if errno != 0 {
		log.Fatalf("utimensat(fd, NULL, times): %v", errno)
	}
	if err := f.Sync(); err != nil {
		log.Fatalf("File.Sync: %v", err)
	}
}
