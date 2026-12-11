On Linux, `sendfile` from a local socket into a local pipe leaves unsent bytes in the socket. When either descriptor is remote, copying data requires a regular file or block device as input.
