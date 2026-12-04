`sendfile` between two local file descriptors on Linux no longer loses data when the input can't seek, such as a socket sending into a full pipe.
