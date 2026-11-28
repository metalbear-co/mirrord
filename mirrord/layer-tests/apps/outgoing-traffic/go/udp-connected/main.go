// Sends datagrams to the remote's UDP echo server at 192.0.2.1:9191 on a socket from
// net.Dial("udp"), and receives the echoes: with Write and Read, with Write and ReadFromUDP, and
// with Write and ReadMsgUDP. The socket's RemoteAddr, and the sources that ReadFromUDP and
// ReadMsgUDP give, must be the remote's address.
package main

import (
	"fmt"
	"log"
	"net"
	"os"
	"time"
)

const ioTimeout = 5 * time.Second

func expectAddr(what string, addr net.Addr) {
	udpAddr, ok := addr.(*net.UDPAddr)
	if !ok || !udpAddr.IP.Equal(net.ParseIP("192.0.2.1")) || udpAddr.Port != 9191 {
		log.Fatalf("%s is %v, expected 192.0.2.1:9191", what, addr)
	}
}

func expectPayload(what string, got []byte, err error, expected string) {
	if err != nil {
		log.Fatalf("%s: %v", what, err)
	}
	if string(got) != expected {
		log.Fatalf("%s: got %q, expected %q", what, got, expected)
	}
}

func main() {
	go func() {
		time.Sleep(25 * time.Second)
		log.Fatal("watchdog timeout, the test program hung")
	}()

	c, err := net.DialTimeout("udp", "192.0.2.1:9191", ioTimeout)
	if err != nil {
		log.Fatalf("net.Dial(udp): %v", err)
	}
	defer c.Close()
	conn := c.(*net.UDPConn)
	expectAddr("RemoteAddr", conn.RemoteAddr())

	buf := make([]byte, 2048)
	payload := fmt.Sprintf("write-read %d", os.Getpid())
	conn.SetDeadline(time.Now().Add(ioTimeout))
	if _, err := conn.Write([]byte(payload)); err != nil {
		log.Fatalf("Write: %v", err)
	}
	n, err := conn.Read(buf)
	expectPayload("Write/Read", buf[:max(n, 0)], err, payload)

	payload = fmt.Sprintf("write-readfrom %d", os.Getpid())
	conn.SetDeadline(time.Now().Add(ioTimeout))
	if _, err := conn.Write([]byte(payload)); err != nil {
		log.Fatalf("Write: %v", err)
	}
	n, from, err := conn.ReadFromUDP(buf)
	expectPayload("Write/ReadFromUDP", buf[:max(n, 0)], err, payload)
	expectAddr("the ReadFromUDP source", from)

	payload = fmt.Sprintf("write-readmsg %d", os.Getpid())
	conn.SetDeadline(time.Now().Add(ioTimeout))
	if _, err := conn.Write([]byte(payload)); err != nil {
		log.Fatalf("Write: %v", err)
	}
	n, _, _, from, err = conn.ReadMsgUDP(buf, nil)
	expectPayload("Write/ReadMsgUDP", buf[:max(n, 0)], err, payload)
	expectAddr("the ReadMsgUDP source", from)
}
