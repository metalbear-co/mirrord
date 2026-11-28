// Accepts a remote connection on a listener whose port the layer subscribes, and checks the
// addresses that the program sees, like `src/accept_remote_connection.rs`. Go's listeners are
// non-blocking, wait for connections with epoll, and use MPTCP when the kernel allows it.
//
//	accept-remote-connection <port> tcp4|tcp
//
// listens with net.Listen on 0.0.0.0:<port> (tcp4), or on :<port> (tcp, dual-stack), whose Addr
// must have the port, and accepts a connection, whose RemoteAddr must be 10.0.0.1, and whose
// LocalAddr must be 10.0.0.42:<port>, the addresses of the tests' remote connections.
package main

import (
	"flag"
	"fmt"
	"log"
	"net"
	"strconv"
	"time"
)

const (
	remotePeerIP   = "10.0.0.1"
	podIP          = "10.0.0.42"
	acceptTimeout  = 5 * time.Second
	watchdogPeriod = 25 * time.Second
)

func main() {
	go func() {
		time.Sleep(watchdogPeriod)
		log.Fatal("watchdog timeout, the test program hung")
	}()

	flag.Parse()
	if flag.NArg() != 2 {
		log.Fatal("usage: accept-remote-connection <port> tcp4|tcp")
	}
	port, err := strconv.Atoi(flag.Arg(0))
	if err != nil || port <= 0 || port > 65535 {
		log.Fatalf("invalid port %s", flag.Arg(0))
	}
	network := flag.Arg(1)
	var addr string
	switch network {
	case "tcp4":
		addr = fmt.Sprintf("0.0.0.0:%d", port)
	case "tcp":
		addr = fmt.Sprintf(":%d", port)
	default:
		log.Fatalf("invalid network %s", network)
	}

	ln, err := net.Listen(network, addr)
	if err != nil {
		log.Fatalf("net.Listen(%s, %s): %v", network, addr, err)
	}
	defer ln.Close()
	// Go fills Addr with getsockname(2).
	listening := ln.Addr().(*net.TCPAddr)
	if !listening.IP.IsUnspecified() || listening.Port != port {
		log.Fatalf("the listener's Addr is %v, expected an unspecified IP with the port %d", listening, port)
	}

	ln.(*net.TCPListener).SetDeadline(time.Now().Add(acceptTimeout))
	conn, err := ln.Accept()
	if err != nil {
		log.Fatalf("Accept, waiting %v for a connection: %v", acceptTimeout, err)
	}
	defer conn.Close()
	remote := conn.RemoteAddr().(*net.TCPAddr)
	if !remote.IP.Equal(net.ParseIP(remotePeerIP)) {
		log.Fatalf("the connection's RemoteAddr is %v, expected %s:<any port>", remote, remotePeerIP)
	}
	local := conn.LocalAddr().(*net.TCPAddr)
	if !local.IP.Equal(net.ParseIP(podIP)) || local.Port != port {
		log.Fatalf("the connection's LocalAddr is %v, expected %s:%d", local, podIP, port)
	}
}
