The seccomp layer mirrors or steals the remote's incoming connections to the ports that the program listens on, choosing the ports with `feature.network.incoming`, as the `LD_PRELOAD` layer does.
