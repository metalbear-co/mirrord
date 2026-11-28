// Connects to a name that Go's own resolver resolves, without cgo, sends `ping`, and expects it
// back from an echo server of the test: `connect <name> <port>`.
package main

import (
	"flag"
	"io"
	"log"
	"net"
	"time"
)

func main() {
	const ioTimeout = 5 * time.Second

	time.AfterFunc(25*time.Second, func() { log.Fatal("watchdog timeout, the test program hung") })

	flag.Parse()
	if flag.NArg() != 2 {
		log.Fatal("usage: connect <name> <port>")
	}
	address := net.JoinHostPort(flag.Arg(0), flag.Arg(1))

	conn, err := net.DialTimeout("tcp4", address, ioTimeout)
	if err != nil {
		log.Fatalf("net.Dial(%s): %v", address, err)
	}
	defer conn.Close()
	conn.SetDeadline(time.Now().Add(ioTimeout))

	if _, err := conn.Write([]byte("ping")); err != nil {
		log.Fatalf("Write: %v", err)
	}
	echo := make([]byte, 4)
	if _, err := io.ReadFull(conn, echo); err != nil || string(echo) != "ping" {
		log.Fatalf("the echo of ping: %q, %v", echo, err)
	}
}
