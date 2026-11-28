// Prints each line of /etc/resolv.conf as `LINE <line>`, and what lstat and readlink of it give as
// `LSTAT symlink | file` and `READLINK <target>`, for the test to check. It reads the file the way
// Go's own resolver does, without cgo, and also checks that an O_PATH open of the file succeeds.
package main

import (
	"fmt"
	"log"
	"os"
	"strings"
	"syscall"
	"time"
)

func main() {
	const path = "/etc/resolv.conf"

	time.AfterFunc(25*time.Second, func() { log.Fatal("watchdog timeout, the test program hung") })

	data, err := os.ReadFile(path)
	if err != nil {
		log.Fatalf("os.ReadFile(%s): %v", path, err)
	}
	for _, line := range strings.Split(strings.TrimSuffix(string(data), "\n"), "\n") {
		fmt.Printf("LINE %s\n", line)
	}

	stat, err := os.Lstat(path)
	if err != nil {
		log.Fatalf("os.Lstat(%s): %v", path, err)
	}
	if stat.Mode()&os.ModeSymlink == 0 {
		fmt.Println("LSTAT file")
	} else {
		fmt.Println("LSTAT symlink")
		target, err := os.Readlink(path)
		if err != nil {
			log.Fatalf("os.Readlink(%s): %v", path, err)
		}
		fmt.Printf("READLINK %s\n", target)
	}

	// The seccomp layer can't give the program an O_PATH descriptor of its mocked file, so the open
	// gets the real file, which such a descriptor can't read anyway.
	const oPath = 0x200000 // Go's syscall package omits Linux's O_PATH.
	fd, err := syscall.Open(path, oPath|syscall.O_CLOEXEC, 0)
	if err != nil {
		log.Fatalf("open(%s, O_PATH): %v", path, err)
	}
	syscall.Close(fd)
}
