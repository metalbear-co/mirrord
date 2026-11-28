// Makes two HTTP requests to the remote's server at 192.0.2.1:80 with net/http, on one kept-alive
// connection, whose RemoteAddr must be the remote's address and whose LocalAddr must be the pod's,
// 10.0.0.42, which the agent gave for the connection. Go takes them from getpeername(2) and
// getsockname(2).
package main

import (
	"context"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/http/httptrace"
	"time"
)

func expectAddr(what string, addr net.Addr, ip string, port int) {
	tcpAddr, ok := addr.(*net.TCPAddr)
	if !ok || !tcpAddr.IP.Equal(net.ParseIP(ip)) || (port >= 0 && tcpAddr.Port != port) {
		log.Fatalf("%s is %v, expected %s:%d", what, addr, ip, port)
	}
}

// get makes a GET request of `path` with `client`, checks the body, and returns the connection's
// addresses.
func get(client *http.Client, path string) (local, remote net.Addr) {
	url := "http://192.0.2.1" + path
	trace := &httptrace.ClientTrace{
		GotConn: func(connection httptrace.GotConnInfo) {
			local, remote = connection.Conn.LocalAddr(), connection.Conn.RemoteAddr()
		},
	}
	request, err := http.NewRequestWithContext(httptrace.WithClientTrace(context.Background(), trace), "GET", url, nil)
	if err != nil {
		log.Fatalf("NewRequest(%s): %v", url, err)
	}
	response, err := client.Do(request)
	if err != nil {
		log.Fatalf("GET %s: %v", url, err)
	}
	body, err := io.ReadAll(response.Body)
	response.Body.Close()
	expected := fmt.Sprintf("Hello from the remote! You requested GET %s\n", path)
	switch {
	case err != nil:
		log.Fatalf("GET %s: reading the body: %v", url, err)
	case response.StatusCode != 200:
		log.Fatalf("GET %s: status %s", url, response.Status)
	case string(body) != expected:
		log.Fatalf("GET %s: body %q, expected %q", url, body, expected)
	}
	return
}

func main() {
	go func() {
		time.Sleep(25 * time.Second)
		log.Fatal("watchdog timeout, the test program hung")
	}()

	client := &http.Client{Timeout: 10 * time.Second, Transport: &http.Transport{Proxy: nil}}
	for _, path := range []string{"/hello", "/again"} {
		local, remote := get(client, path)
		expectAddr("RemoteAddr of "+path, remote, "192.0.2.1", 80)
		expectAddr("LocalAddr of "+path, local, "10.0.0.42", -1)
	}
}
