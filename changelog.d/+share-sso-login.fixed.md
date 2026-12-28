`mirrord exec --share` works while you're logged in to the operator with `mirrord login`. It failed with "This session has no target namespace, so it has no share link" right after the session connected.
Sessions under `mirrord login` also show why an agent couldn't start, instead of only a timeout.
