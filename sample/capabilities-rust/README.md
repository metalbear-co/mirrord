# capabilities-rust

A small HTTP backend whose endpoints each use one thing that mirrord gives a local process: the target's environment
variables, its files, its outgoing network and its incoming connections. Deploy it, run a second copy locally under
mirrord, and compare what the two answer.

## Layout

- `backend/`: the backend, an axum server, and the `Dockerfile` of its image
- `demo/ecs/mirrord.json`: a mirrord configuration for a deployed backend that is a serverless target, such as an
  [Amazon ECS](../../docs/docs/using-mirrord/beyond-kubernetes/ecs.md) service

## Run the backend

```sh
cargo run -p capabilities-rust-backend
```

The backend listens on `0.0.0.0:8080`. `DEMO_BIND_ADDR` and `DEMO_BIND_PORT` set another address, and
`DEMO_OUTGOING_TIMEOUT_MS` sets the timeout of `/outgoing`, which is 2000 by default.

To build the image, run this in the sample's directory:

```sh
docker build -f backend/Dockerfile --target runtime -t capabilities-rust-backend .
```

## Run it under mirrord

`demo/ecs/mirrord.json` targets the serverless service `demo-service` in the environment `demo-env`. It steals only the
HTTP requests whose `baggage` header contains `mirrord-session=<key>`, so the deployed backend keeps answering all
other requests.

```sh
mirrord exec -f demo/ecs/mirrord.json --key my-key -- cargo run -p capabilities-rust-backend
```

Then send the same request with the header and without it:

```sh
curl "$BACKEND/demo/api/meta"
curl -H "baggage: mirrord-session=my-key" "$BACKEND/demo/api/meta"
```

The first answer comes from the deployed backend, and the second from the local one, with another `pid` and
`startup_unix_secs`.

## Backend endpoints

The backend serves each endpoint at its path and under `/demo/api`.

- `GET /healthz`
- `GET /meta`: the hostname, the process ID and the start time of the process that answers
- `GET /env`: the environment variables of that process
- `GET /file?path=/etc/hostname`: the content of the file, with invalid UTF-8 decoded lossily
- `GET /outgoing?url=https://example.com`: the status and the body of a `GET` request that the backend sends
- `GET /sockets`, `/sockets/exec`, `/sockets/fork` and `/listener/exec`: what a child process observes about the
  request's connection, or about the server's listener, after it inherits it. `backend/src/inheritance.rs` describes
  them.
