// Connects to the remote from many goroutines at the same time, and closes the sockets, so that
// the test can check that the supervisor closes the intproxy's connections once the sockets are
// gone. The first argument is the number of goroutines, and the second the number of iterations
// of each goroutine. In each iteration, a goroutine makes an HTTP request to 192.0.2.1:80 with
// net/http on a new connection, and a UDP echo with 192.0.2.1:9191 on a socket from
// net.Dial("udp"). Then the program prints CLOSED, and keeps running for 20 s, so that the test
// sees the closes while the program runs.
package main

import (
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"strconv"
	"sync"
	"time"
)

const ioTimeout = 5 * time.Second

func get(client *http.Client) {
	response, err := client.Get("http://192.0.2.1/stress")
	if err != nil {
		log.Fatalf("GET /stress: %v", err)
	}
	body, err := io.ReadAll(response.Body)
	response.Body.Close()
	expected := "Hello from the remote! You requested GET /stress\n"
	switch {
	case err != nil:
		log.Fatalf("GET /stress: reading the body: %v", err)
	case response.StatusCode != 200:
		log.Fatalf("GET /stress: status %s", response.Status)
	case string(body) != expected:
		log.Fatalf("GET /stress: body %q, expected %q", body, expected)
	}
}

func echo(id, iteration int) {
	c, err := net.DialTimeout("udp", "192.0.2.1:9191", ioTimeout)
	if err != nil {
		log.Fatalf("goroutine %d: net.Dial(udp): %v", id, err)
	}
	defer c.Close()
	payload := fmt.Sprintf("stress-%d-%d", id, iteration)
	buf := make([]byte, 256)
	c.SetDeadline(time.Now().Add(ioTimeout))
	if _, err := c.Write([]byte(payload)); err != nil {
		log.Fatalf("goroutine %d: Write: %v", id, err)
	}
	n, err := c.Read(buf)
	if err != nil || string(buf[:n]) != payload {
		log.Fatalf("goroutine %d: the echo of %q: %q, %v", id, payload, buf[:max(n, 0)], err)
	}
}

func main() {
	go func() {
		time.Sleep(25 * time.Second)
		log.Fatal("watchdog timeout, the test program hung")
	}()

	flag.Parse()
	if flag.NArg() != 2 {
		log.Fatal("usage: many-connections <goroutines> <iterations>")
	}
	goroutines, goroutinesErr := strconv.Atoi(flag.Arg(0))
	iterations, iterationsErr := strconv.Atoi(flag.Arg(1))
	if goroutinesErr != nil || iterationsErr != nil {
		log.Fatalf("invalid arguments %s %s", flag.Arg(0), flag.Arg(1))
	}

	var wait sync.WaitGroup
	for id := range goroutines {
		wait.Add(1)
		go func() {
			defer wait.Done()
			for iteration := range iterations {
				// A new connection for each request.
				client := &http.Client{
					Timeout:   10 * time.Second,
					Transport: &http.Transport{Proxy: nil, DisableKeepAlives: true},
				}
				get(client)
				echo(id, iteration)
			}
		}()
	}
	wait.Wait()

	fmt.Println("CLOSED")
	time.Sleep(20 * time.Second)
}
