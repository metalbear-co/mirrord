// Exits with the code in its argument, which the wrapper must exit with too.
package main

import (
	"flag"
	"log"
	"os"
	"strconv"
)

func main() {
	flag.Parse()
	if flag.NArg() != 1 {
		log.Fatal("usage: exit-code <code>")
	}
	code, err := strconv.Atoi(flag.Arg(0))
	if err != nil {
		log.Fatal(err)
	}
	os.Exit(code)
}
