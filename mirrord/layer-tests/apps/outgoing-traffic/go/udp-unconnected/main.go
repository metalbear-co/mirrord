// Sends datagrams to the remote's UDP echo server at the address in its argument on a socket from
// net.ListenUDP, and receives the echoes: with WriteToUDP and ReadFromUDP, with WriteMsgUDP and
// ReadMsgUDP, and with two echoes that wait to be received at the same time. The source of each
// echo must be the server's address.
package main

import (
	"flag"
	"fmt"
	"log"
	"net"
	"os"
	"syscall"
	"time"
)

const ioTimeout = 5 * time.Second

func expectEcho(what string, got []byte, from *net.UDPAddr, err error, expected string, server *net.UDPAddr) {
	switch {
	case err != nil:
		log.Fatalf("%s: %v", what, err)
	case string(got) != expected:
		log.Fatalf("%s: got %q, expected %q", what, got, expected)
	case !from.IP.Equal(server.IP) || from.Port != server.Port:
		log.Fatalf("the %s source is %v, expected %v", what, from, server)
	}
}

func main() {
	go func() {
		time.Sleep(25 * time.Second)
		log.Fatal("watchdog timeout, the test program hung")
	}()

	flag.Parse()
	if flag.NArg() != 1 {
		log.Fatal("usage: udp-unconnected <server address>")
	}
	server, err := net.ResolveUDPAddr("udp4", flag.Arg(0))
	if err != nil {
		log.Fatalf("the server address %s: %v", flag.Arg(0), err)
	}

	conn, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4zero, Port: 0})
	if err != nil {
		log.Fatalf("net.ListenUDP: %v", err)
	}
	defer conn.Close()
	buf := make([]byte, 2048)

	payload := fmt.Sprintf("writeto-readfrom %d", os.Getpid())
	conn.SetDeadline(time.Now().Add(ioTimeout))
	if _, err := conn.WriteToUDP([]byte(payload), server); err != nil {
		log.Fatalf("WriteToUDP: %v", err)
	}
	n, from, err := conn.ReadFromUDP(buf)
	expectEcho("WriteToUDP/ReadFromUDP", buf[:max(n, 0)], from, err, payload, server)

	payload = fmt.Sprintf("writemsg-readmsg %d", os.Getpid())
	conn.SetDeadline(time.Now().Add(ioTimeout))
	if _, _, err := conn.WriteMsgUDP([]byte(payload), nil, server); err != nil {
		log.Fatalf("WriteMsgUDP: %v", err)
	}
	n, _, flags, from, err := conn.ReadMsgUDP(buf, nil)
	expectEcho("WriteMsgUDP/ReadMsgUDP", buf[:max(n, 0)], from, err, payload, server)
	if flags&syscall.MSG_TRUNC != 0 {
		log.Fatalf("ReadMsgUDP: MSG_TRUNC is set")
	}

	// Two datagrams that wait at the same time.
	first, second := fmt.Sprintf("burst-1 %d", os.Getpid()), fmt.Sprintf("burst-2 %d", os.Getpid())
	conn.SetDeadline(time.Now().Add(ioTimeout))
	for _, payload := range []string{first, second} {
		if _, err := conn.WriteToUDP([]byte(payload), server); err != nil {
			log.Fatalf("WriteToUDP of the burst: %v", err)
		}
	}
	for _, payload := range []string{first, second} {
		n, from, err := conn.ReadFromUDP(buf)
		expectEcho("burst ReadFromUDP", buf[:max(n, 0)], from, err, payload, server)
	}
}
