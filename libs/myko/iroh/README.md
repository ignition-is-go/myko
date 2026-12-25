# myko-iroh

Runs a node on an iroh endpoint and keeps it connected with its peers. What is said on a connection is in `myko-peer`.

```rust,ignore
let handle = Peering::start(endpoint.clone(), Options::default(), move |options, run| {
    Hub::open(identity, journal, build, env, options, run)
})
.await?;
let router = Router::builder(endpoint).accept(ALPN, handle.clone()).spawn();

handle.dial(peer_key, peer_address, About::Everything).await?;
handle.with(move |node| node.write(root, draft)).await??;
```

Give the endpoint `.transport_config(options.transport().build())`. Without it a connection may store 1.25 MB on each stream before this crate sees it.

The program makes the endpoint. So it decides which relays, lookups and local addresses are used, and other protocols share the endpoint. This crate names none. The endpoints of the tests have no relay, no lookup and no port mapping, and are bound to this machine.

## How it runs

One thread owns the node, since a journal write blocks. Everything else hands it work. In each round the program's own work goes first for `work_ms`. Then the connections take turns for `round_ms`, by the shares of `myko-peer`. Letting one in, checking its proof, a frame and its end each cost it a turn. Then all that was written is stored in one flush, which is charged to those who had it written, and what rests on it is sent. A connection's next frame is read only after its last one was taken. So a peer that sends much waits for itself, and one that reads nothing holds up nobody else.

While the thread is kept by one piece of work, it hears nobody. Of such a time only two ticks count against a peer that owes an answer.

A peer that was given to `dial` is dialed whenever it is not connected. After a connection was lost the wait is `dial_first_ms`. It doubles while the dials fail. It is as at first when a dial got through, when the peer called, when this node's own addresses change, when `dial` names another address and by `nudge`.

A connection that falls silent without an end is given up after 30 seconds, which is the endpoint's idle time. The program can set another in the endpoint's transport configuration.

## Strangers

`dial` tells the hub which endpoint a peer has, so that peer has a place of its own when it is the one that dials. For a peer that only dials this node, use `expect`. The first frame of a connection is checked in the task that read it, and the node's thread gives them the share of their class. Those whose first turn did not come have the same places as in the hub. Events of guests have room of their own, so they push out no other. The program hears of strangers in one `Event::TurnedAway` for each cause and tick, and the same goes to `tracing`.

What someone with many keys and addresses can still do:

- Fill the endpoint's socket. All protocols of the endpoint read from it, and the kernel drops what it has no room for, those of a named peer among them. That is the wait which is left under attack, and only a limit in front of the endpoint helps.
- Make the endpoint do handshakes, each with its memory until it is over.
- Take the places of guests with node keys that nobody named. `Admit::Only` ends that.

`Peering::load` tells what kept the node's thread longest.

## Options

0 is no limit in all of them.

| Option | Default | |
| --- | --- | --- |
| `peer` | | The options of `myko-peer` |
| `dial_first_ms`, `dial_most_ms` | 200 ms, 30 s | The first and the longest wait before a dial |
| `dial_try_ms`, `dial_ms` | 2 s, 10 s | How long the first dial and a later one may take. The endpoint has a limit of its own |
| `frame_ms` | 30 s | The rest of a frame after its length |
| `window_bytes` | 1 MiB | Bytes on their way from one peer |
| `stranger_window_bytes` | 16 KiB | The same before its proof, with `transport()` |
| `tick_ms` | 250 ms | How often the hub looks at the clock |
| `work_ms` | 20 ms | How long the program's work goes first in a round |
| `round_ms` | 5 ms | How long peers are heard before a flush |
| `events` | 1024 | Events kept for a slow reader, and as many of guests |

## Tests

`tests/connect.rs` runs nodes in one process, with peers that send garbage, too much, too little or nothing, and one that passes a proof on. `tests/strangers.rs` sends crowds, and `examples/storm.rs` measures larger ones. `tests/fair.rs` has guests send without end. `tests/soak.rs` runs processes that write while they are killed, stopped and cut from each other. `MYKO_SOAK_SECONDS` and `MYKO_SOAK_NODES` make it long. `examples/measure.rs` prints how soon a write shows and what peers cost.
