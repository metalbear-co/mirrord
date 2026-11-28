The seccomp layer sends the outgoing TCP and UDP traffic through the remote, deciding which traffic goes there with the `feature.network.outgoing` configuration, as the `LD_PRELOAD` layer does.
