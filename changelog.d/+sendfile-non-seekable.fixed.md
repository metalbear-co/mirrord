On Linux, `sendfile` from a local socket into a local pipe leaves unsent bytes in the socket. When either descriptor is remote, the input must be a regular file or block device.
