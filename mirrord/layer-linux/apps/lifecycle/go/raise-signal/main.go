// Raises the signal whose number is its argument, with the signal's default action, so that the
// signal kills the program, and the wrapper must die by the same signal.
package main

import (
	"flag"
	"log"
	"os"
	"strconv"
	"syscall"
	"time"
)

func main() {
	flag.Parse()
	if flag.NArg() != 1 {
		log.Fatal("usage: raise-signal <signal>")
	}
	signal, err := strconv.Atoi(flag.Arg(0))
	if err != nil {
		log.Fatal(err)
	}
	// Without `signal.Notify`, the Go runtime dies from the signal with its default action.
	if err := syscall.Kill(os.Getpid(), syscall.Signal(signal)); err != nil {
		log.Fatal(err)
	}
	time.Sleep(2 * time.Second)
	log.Fatalf("still alive after signal %d", signal)
}
