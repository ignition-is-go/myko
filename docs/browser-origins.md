# Which web pages a server answers

A web page that is open in a browser can send requests to any server that the
browser can reach, also to one on the same machine. The browser names the page's
origin on those requests. A Myko server answers a request that names an origin
only when that is the server's own origin or one that the operator listed.
Everything else gets `403 Forbidden`, and the log names the origin and the
setting. A program names no origin and is served as before.

A request that comes in over loopback must also ask for a host that means
loopback: `localhost`, a name under it, `127.0.0.0/8` or `[::1]`. The host of a
listed origin is served too.

## For an operator

```sh
MYKO_ALLOWED_ORIGINS=https://console.example.com,http://127.0.0.1:8080
```

An entry is `scheme://host`, with the port where it is not the scheme's own.
There is no wildcard. A server does not start with an entry that is no origin.
List an origin when:

- the UI has another host or port than the server, such as a development server;
- a proxy does not pass on the `Host` that the browser sent, or leaves out its
  port. `Forwarded` and `X-Forwarded-Host` never make an origin the server's
  own, since a page can write them;
- a TLS proxy on the same machine reaches the server over loopback, whatever
  kind of client is behind it;
- a desktop shell loads its pages from a scheme of its own, such as
  `tauri://localhost`. A page from a `file:` address or in a sandboxed frame has
  the origin `null`, which cannot be listed.

A UI that the server's own host and port serves, directly or through a proxy
that keeps `Host`, needs no entry.

`POST` to the MCP path needs `Content-Type: application/json`. The server
answers no preflight request, so a page on another origin uses the WebSocket.

## For the author of a service

`MykoServer::run` and every `router::route_connection*` make the check, with the
operator's list. There is nothing to call. A service that reads the list from
its own configuration adds it with `MykoServerBuilder::with_allowed_origins`.

A service that reads requests from a listener of its own calls `router::admit`
after `router::read_request_head`. It returns the `AdmittedRequest` that every
handler takes, or answers 403 itself:

```rust,ignore
let Some(head) = router::read_request_head(&mut stream).await? else { return Ok(()) };
let Some(head) = router::admit(&mut stream, peer, &ctx, head).await? else { return Ok(()) };
mcp::ws::handle_myko_ws_upgrade_with_access(stream, peer, ctx, head, access).await
```

For a route in another HTTP library, give the request's headers and the
connection's local address to `ctx.allowed_origins().check(..)`.

## What it does not cover

A server without sign-in that listens on a network address answers a page whose
own host name resolves to that address. Only sign-in protects such a server.
