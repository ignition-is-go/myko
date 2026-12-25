# Which web pages a server answers

A web page that is open in a browser can send requests to any server that the
browser can reach, also to one on the same machine. The browser names the page's
origin on those requests. A Myko server answers a request that names an origin
only when that is the server's own origin or one that the operator listed.
Everything else gets `403 Forbidden`, and the log names the origin or the host
and the setting.

Anybody can point a name of their own at any address, and a page opened by such
a name looks like the server's own. So the name counts too:

| Caller | Hosts at which a page is the server's own |
| --- | --- |
| signed in | any, since a page under a foreign name brings no session |
| not signed in | an IP address, a name without a dot such as `console`, a `.local` name, `localhost` and names under it, the host of a listed origin |

A caller has signed in when a `MykoAuthProvider` verified the credentials that
the request brought. Nobody has on a listener without a provider. On one whose
provider admits anonymous callers, a caller without credentials has not. An
identity that a provider gives to a caller without credentials does not count.

A request that comes in over loopback must ask for an IP address, `localhost`, a
name under it, or the host of a listed origin. This holds with sign-in too, and
for programs.

## Programs

Most programs name no origin. Some WebSocket libraries name the address they
connect to, such as `ws://console.example.com:5155`. No page has an origin with
the scheme `ws` or `wss`, so that counts as none. Over the network both are
served whatever host they ask for. Over loopback they are served at an IP
address, `0.0.0.0` and `[::]` included, and at `localhost`. A program that
reaches the server over loopback by the machine's own name, such as
`ws://workstation:5155`, is refused until `http://workstation:5155` is listed.

A program that names an `http` or `https` origin cannot be told from a page and
follows the rules for pages. Some libraries send `http://` and the host they
connect to. Without sign-in they are served at an address or a name without a
dot, and at a name with a dot once it is listed.

## Pages of people who have not signed in

A UI that people open by a name with a dot, and that shows something before they
sign in, gets nothing from the server until its origin is listed. That holds for
a link that shows a public view too. The WebSocket and MCP answer 403. A browser
tells the page only that the connection failed. The log names the origin.

- Documents about sign-in are served under any name, so the page can start it.
- A server that serves nobody without sign-in answers 401 as before. Only MCP
  requests that a page sends before the sign-in, such as `initialize` and
  `tools/list`, get 403. A program that names no origin gets its answer as
  before.
- The session of a connection is fixed when it opens. After signing in, the
  client connects again with its token and is served.
- A connection ends when its token expires. It does not go on as an anonymous
  one. Connecting again without a token follows the rule above.

## For an operator

```sh
MYKO_ALLOWED_ORIGINS=https://console.example.com,http://127.0.0.1:8080
```

An entry is `scheme://host`, with the port where it is not the scheme's own.
There is no wildcard. A server does not start with an entry that is no origin.
List an origin when:

- the UI has another host or port than the server, such as a development server;
- people open the server by a name with a dot and it serves callers who have not
  signed in, because it has no sign-in or because its provider admits anonymous
  callers;
- a proxy signs people in and the server does not. The server cannot see that,
  and other ways to it can lead past the proxy. List the origin people open;
- a proxy does not pass on the `Host` that the browser sent, or leaves out its
  port. `Forwarded` and `X-Forwarded-Host` never make an origin the server's
  own, since a page can write them;
- a TLS proxy on the same machine reaches the server over loopback, whatever
  kind of client is behind it;
- a desktop shell loads its pages from a scheme of its own, such as
  `tauri://localhost`. A page from a `file:` address or in a sandboxed frame has
  the origin `null`, which cannot be listed.

Set the list before the upgrade to the first version with this check.

Any other UI that the server's own host and port serves, directly or through a
proxy that keeps `Host`, needs no entry. A server that starts with an empty list
and serves callers without sign-in logs once what it will refuse. A service with
a listener of its own does not log that, only each refusal.

`POST` to the MCP path needs `Content-Type: application/json`. The server
answers no preflight request, so a page on another origin uses the WebSocket.

## For the author of a service

`MykoServer::run` and every `router::route_connection*` make the check, with the
operator's list. There is nothing to call. A service that reads the list from
its own configuration adds it with `MykoServerBuilder::with_allowed_origins`.

A provider admits anonymous callers after `with_anonymous_access`, with an OAuth
server of its own, or
when the process declares a public operation or event.
`MykoAuthProvider::admits_anonymous` tells. A service that checks a session
itself and then routes the connection without a provider counts as without
sign-in. It adds the origin people open with `with_allowed_origins`.

The handlers in `mcp::http` and `mcp::ws` that take an `HttpRequestHead`, and
`WsHandler::handle_connection`, make it too. The caller has signed in when the
session they are given has an identity, or when their provider verifies the
request's credentials.

`WsHandler::handle_upgraded*` take a connection after its handshake, so they
cannot see the request. **They make no check.** They are deprecated and still
serve. Use
`mcp::ws::handle_myko_ws_upgrade_with_access_and_auth`, which performs the
handshake. A service that must do that itself, or that answers paths of its own,
calls `router::admit` before it, with the provider that will authenticate the
request. It returns the request, or answers 403 itself. When that provider then
admits the caller without an identity, the service calls it again with `None`
before it answers the handshake:

```rust,ignore
let Some(head) = router::read_request_head(&mut stream).await? else { return Ok(()) };
let Some(head) = router::admit(&mut stream, peer, &ctx, head, None).await? else { return Ok(()) };
```

For a route in another HTTP library, give the request's headers, the
connection's local address and whether the caller has signed in to
`ctx.allowed_origins().check(..)`. HTTP/2 carries the host in `:authority`, so
pass that as `host`.

## What it does not cover

A browser names no origin when a page reads from its own, so a plain `GET`
passes under any name. On Myko's own paths such a `GET` answers with no rows:
the MCP path gives its status or an event stream that carries only keepalives,
and the documents about sign-in are public. A route of the service's own that
answers a `GET` with something private and has no sign-in also calls
`AllowedOrigins::check_host`.
