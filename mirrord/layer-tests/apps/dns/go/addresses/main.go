// Checks the addresses that Go's own resolver gives for a name in a family, without cgo, which
// must be the IPs of the arguments, in any order: `addresses inet | inet6 <name> <ip>...`.
package main

import (
	"context"
	"flag"
	"log"
	"net"
	"slices"
	"time"
)

func main() {
	time.AfterFunc(25*time.Second, func() { log.Fatal("watchdog timeout, the test program hung") })

	flag.Parse()
	if flag.NArg() < 3 || (flag.Arg(0) != "inet" && flag.Arg(0) != "inet6") {
		log.Fatal("usage: addresses inet | inet6 <name> <ip>...")
	}
	network := "ip4"
	if flag.Arg(0) == "inet6" {
		network = "ip6"
	}
	name := flag.Arg(1)
	// The IPs in the form of `IP.String`, so that they compare equal to the addresses of the lookup.
	var expected []string
	for _, arg := range flag.Args()[2:] {
		ip := net.ParseIP(arg)
		if ip == nil {
			log.Fatalf("%s isn't an IP", arg)
		}
		expected = append(expected, ip.String())
	}
	slices.Sort(expected)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	ips, err := (&net.Resolver{PreferGo: true}).LookupIP(ctx, network, name)
	if err != nil {
		log.Fatalf("LookupIP(%s, %s): %v", network, name, err)
	}
	var addresses []string
	for _, ip := range ips {
		addresses = append(addresses, ip.String())
	}
	slices.Sort(addresses)
	if !slices.Equal(addresses, expected) {
		log.Fatalf("LookupIP(%s, %s): %v, expected %v", network, name, addresses, expected)
	}
}
