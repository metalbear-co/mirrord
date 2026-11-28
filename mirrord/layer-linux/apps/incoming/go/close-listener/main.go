// Closes a listener whose port the supervisor subscribed, which the supervisor then unsubscribes
// while the program still runs, like `src/close_listener.rs`. Go's listeners prefer MPTCP, but the
// seccomp filter makes the creation of an MPTCP socket fail, so the listener falls back to TCP,
// whose destruction the supervisor sees.
//
//	close-listener <port> <linger ms>
//
// listens with net.Listen on :<port>, prints LISTENING, closes the listener, prints CLOSED, and
// sleeps <linger ms>.
package main

import (
	"flag"
	"fmt"
	"log"
	"net"
	"strconv"
	"time"
)

const watchdogPeriod = 25 * time.Second

func main() {
	go func() {
		time.Sleep(watchdogPeriod)
		log.Fatal("watchdog timeout, the test program hung")
	}()

	flag.Parse()
	if flag.NArg() != 2 {
		log.Fatal("usage: close-listener <port> <linger ms>")
	}
	port, err := strconv.Atoi(flag.Arg(0))
	if err != nil || port <= 0 || port > 65535 {
		log.Fatalf("invalid port %s", flag.Arg(0))
	}
	linger, err := strconv.Atoi(flag.Arg(1))
	if err != nil {
		log.Fatalf("invalid linger %s", flag.Arg(1))
	}

	ln, err := net.Listen("tcp", fmt.Sprintf(":%d", port))
	if err != nil {
		log.Fatalf("net.Listen: %v", err)
	}
	fmt.Println("LISTENING")
	ln.Close()
	fmt.Println("CLOSED")
	time.Sleep(time.Duration(linger) * time.Millisecond)
}
