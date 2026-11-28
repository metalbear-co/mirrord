// Checks the addresses of a remote name and of a local name in many goroutines at the same time,
// with Go's own resolver, without cgo: `stress <goroutines> <iterations>` checks the addresses of
// remote.test and local.test <iterations> times in each of <goroutines> goroutines.
package main

import (
	"context"
	"flag"
	"log"
	"net"
	"slices"
	"strconv"
	"sync"
	"time"
)

var resolver = &net.Resolver{PreferGo: true}

// checkLookup resolves `name` with LookupHost and LookupIP("ip4"), and checks that its only
// address is `expected`.
func checkLookup(name, expected string) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	addrs, err := resolver.LookupHost(ctx, name)
	switch {
	case err != nil:
		log.Fatalf("LookupHost(%s): %v", name, err)
	case !slices.Equal(addrs, []string{expected}):
		log.Fatalf("LookupHost(%s): %v, expected [%s]", name, addrs, expected)
	}

	ips, err := resolver.LookupIP(ctx, "ip4", name)
	switch {
	case err != nil:
		log.Fatalf("LookupIP(ip4, %s): %v", name, err)
	case len(ips) != 1 || ips[0].String() != expected:
		log.Fatalf("LookupIP(ip4, %s): %v, expected [%s]", name, ips, expected)
	}
}

func main() {
	time.AfterFunc(25*time.Second, func() { log.Fatal("watchdog timeout, the test program hung") })

	flag.Parse()
	if flag.NArg() != 2 {
		log.Fatal("usage: stress <goroutines> <iterations>")
	}
	goroutines, goroutinesErr := strconv.Atoi(flag.Arg(0))
	iterations, iterationsErr := strconv.Atoi(flag.Arg(1))
	if goroutinesErr != nil || iterationsErr != nil {
		log.Fatalf("invalid arguments %s %s", flag.Arg(0), flag.Arg(1))
	}

	var wait sync.WaitGroup
	for range goroutines {
		wait.Go(func() {
			for range iterations {
				checkLookup("remote.test", "192.0.2.1")
				checkLookup("local.test", "198.51.100.7")
			}
		})
	}
	wait.Wait()
}
