Fixed `mirrord exec` on Windows timing out at injection when `TMP` or `TEMP` is longer than 260 characters and the program is long-path aware, as Python is.
