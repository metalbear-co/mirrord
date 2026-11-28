// Prints the content of the file at the path in its argument. The supervisor traps the `open` of
// the local file and tells the kernel to execute it, so the program shows that such a syscall
// completes.
package main

import (
	"flag"
	"log"
	"os"
)

func main() {
	flag.Parse()
	if flag.NArg() != 1 {
		log.Fatal("usage: cat <path>")
	}
	content, err := os.ReadFile(flag.Arg(0))
	if err != nil {
		log.Fatal(err)
	}
	os.Stdout.Write(content)
}
