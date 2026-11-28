// Checks the addresses that Go's own resolver gives for names, without cgo. Each argument is a
// check `<name>=<ip>`, `<name>=any` or `<name>=none`: LookupHost and LookupIP("ip4") of <name>, and
// of it as a fully qualified name, must give exactly <ip>, any address with `any`, or fail with
// `none`.
package main

import (
	"context"
	"flag"
	"log"
	"net"
	"slices"
	"strings"
	"time"
)

var resolver = &net.Resolver{PreferGo: true}

// checkLookup resolves `name`, and checks that the addresses are exactly `expected`, any address
// for `any`, or that the lookup fails for `none`.
func checkLookup(name, expected string) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	addrs, err := resolver.LookupHost(ctx, name)
	switch {
	case expected == "none" && err != nil:
		return
	case expected == "none":
		log.Fatalf("LookupHost(%s): %v, expected a failure", name, addrs)
	case err != nil:
		log.Fatalf("LookupHost(%s): %v", name, err)
	case expected == "any":
		return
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
	if flag.NArg() < 1 {
		log.Fatal("usage: resolve <name>=<expected>...")
	}
	for _, check := range flag.Args() {
		name, expected, found := strings.Cut(check, "=")
		if !found {
			log.Fatalf("%s isn't <name>=<expected>", check)
		}
		checkLookup(name, expected)
		if !strings.HasSuffix(name, ".") {
			checkLookup(name+".", expected)
		}
	}
}
