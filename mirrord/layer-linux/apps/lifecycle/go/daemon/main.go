// Starts a daemon in a new session, and exits, so that the supervisor must adopt the daemon and
// keep serving it after the program and the wrapper exit.
//
// Usage: daemon <in> <out>
//
// The daemon waits until the program has exited, and 2 more seconds, then reads <in>, and writes
// `<parent>\n<content of in>` to <out>, atomically. <parent> is the command line of its parent once
// the program has exited, with spaces between the arguments.
package main

import (
	"flag"
	"fmt"
	"log"
	"os"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// exited reports whether the process has exited: it's gone, or it's a zombie.
func exited(pid int) bool {
	stat, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
	if err != nil {
		return true
	}
	fields := strings.Fields(string(stat[strings.LastIndexByte(string(stat), ')')+1:]))
	return len(fields) > 0 && (fields[0] == "Z" || fields[0] == "X")
}

// start starts the daemon, which is this executable again, in a session of its own. The supervisor
// adopts the daemon once the program exits. Go can't fork without executing.
func start(in, out string) {
	null, err := os.OpenFile("/dev/null", os.O_RDWR, 0)
	if err != nil {
		log.Fatal(err)
	}
	exe, err := os.Executable()
	if err != nil {
		log.Fatal(err)
	}
	_, err = os.StartProcess(
		exe,
		[]string{os.Args[0], "-program", strconv.Itoa(os.Getpid()), in, out},
		&os.ProcAttr{
			Files: []*os.File{null, null, null},
			Sys:   &syscall.SysProcAttr{Setsid: true},
		},
	)
	if err != nil {
		log.Fatal(err)
	}
}

// serve is the work of the daemon, which copies <in> to <out> once the process `program` has
// exited. Its stderr is `/dev/null`, so its exit code is all that it reports.
func serve(program int, in, out string) {
	deadline := time.Now().Add(20 * time.Second)
	for !exited(program) {
		if time.Now().After(deadline) {
			os.Exit(1)
		}
		time.Sleep(10 * time.Millisecond)
	}
	// The daemon waits 2 more seconds, so that the test can see that nothing waits for the daemon.
	time.Sleep(2 * time.Second)

	content, err := os.ReadFile(in)
	if err != nil {
		os.Exit(1)
	}
	// The first line is the parent's command line, with spaces between the arguments.
	parent, _ := os.ReadFile(fmt.Sprintf("/proc/%d/cmdline", os.Getppid()))
	result := strings.ReplaceAll(string(parent), "\x00", " ") + "\n" + string(content)
	// The daemon writes a temporary file and renames it into place, so that the test never reads
	// a partial file.
	if err := os.WriteFile(out+".tmp", []byte(result), 0o644); err != nil {
		os.Exit(1)
	}
	if err := os.Rename(out+".tmp", out); err != nil {
		os.Exit(1)
	}
}

func main() {
	program := flag.Int("program", 0, "the pid of the program that the daemon serves, given only to the daemon")
	flag.Parse()
	if flag.NArg() != 2 {
		log.Fatal("usage: daemon <in> <out>")
	}
	in, out := flag.Arg(0), flag.Arg(1)
	if *program == 0 {
		start(in, out)
	} else {
		serve(*program, in, out)
	}
}
