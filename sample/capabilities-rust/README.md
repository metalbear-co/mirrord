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
- `GET /shop/checkout`: the cart with its prices
- `POST /shop/cart/items` with `{"sku": "croissant"}`: adds one item, and returns the checkout. The products are
  `sourdough`, `croissant` and `coffee-beans`.
- `DELETE /shop/cart`: puts the starting cart back, and returns the checkout
- `GET`, `DELETE /shop/store/cart` and `POST /shop/store/cart/items`: the cart store, which only the backend calls

## The shop

The shop shows a session that changes code while it keeps using the deployed backend's state. The cart lives in the
memory of the backend that serves the `/shop/store` routes. The checkout and cart routes never read that memory. They
request the cart over HTTP from `DEMO_CART_STORE_URL`, which defaults to the backend's own port on loopback. Each
backend task has its own cart, so the shop needs a service with one task.

With `demo/ecs/mirrord.json`, a local backend makes that request from the target, so the deployed backend answers
it. To show it:

1. Request `/demo/api/shop/checkout` without a session header. The deployed backend prices the starting cart at $42.00.
2. Start the local backend under mirrord, with a discount added to `discounts` in `backend/src/shop.rs`.
3. Repeat the request with the session header. The total has the discount, and the items are the same.
4. Add an item without the session header, then repeat both requests. Both show the new item, because both read the
   cart that the deployed backend holds.
