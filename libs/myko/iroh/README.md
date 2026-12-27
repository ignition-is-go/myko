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

Give the endpoint `.transport_config(options.transport().build())`. Without it a connection may store 1.25 MB on each stream before this crate sees it, and `window_bytes` is no limit for one channel.

The program makes the endpoint. So it decides which relays, lookups and local addresses are used, and other protocols share the endpoint. This crate names none. The endpoints of the tests have no relay, no lookup and no port mapping, and are bound to this machine.

## Streams

`First` is the stream that the dialer opens, on which both sides send. The three other channels of `myko-peer` have a stream each way, which a side opens once it knows what the peer takes. It begins with the number of the channel in one byte. A stream before the proof, a second one for a channel or one that ends closes the connection. A close ends all streams at once.

`First` has the higher priority, and the endpoint sends what waits there before all else. The others are equal and take turns by packets. Each stream has a window of its own, and the connection has room for all four. So one that is not read takes nothing from the others.

What a line itself holds cannot be overtaken. A vote on a line of 100 kB in a second, with 64 KiB waiting in a router, takes 0.6 s.

## How it runs

One thread owns the node, since a journal write blocks. Everything else hands it work. In each round the program's own work goes first for `work_ms`. Then the connections take turns for `round_ms`, by the shares of `myko-peer`, and each gets one turn in a round. When the program's work and the disk take long, the turns go on for one `round_part` of that time, and a connection with more to do has another one after all others. So an ask that takes a hundred slices takes as long as its share of the time, and not a hundred rounds. What arrives meanwhile is heard in the next round, so a long message takes about one round for each of its parts, which are of `ahead_bytes` of `myko-peer`. A turn lets one in, hears one frame of it on whichever channel, or ends it. Then all that was written is stored in one flush, which is charged to those who had it written, and what rests on it is sent. The next frame of a channel is read only when the last one has its turn. So a peer that sends much waits for itself, and one that reads nothing holds up nobody else.

A program whose own thread has to own the node, such as one with a store that writes to the same journal, uses `Peering::stepped`. It gives the same `Peering`, and a `Stepper` that does nothing by itself. The thread asks `rest` how long it may sleep, is woken by a function of its own, and calls `step` for one round with its own work first. What that wrote is stored with what the peers brought, in the order above, before `step` returns. `Peering::start` is a thread that does nothing else.

```rust,ignore
let (peering, mut node) = Peering::stepped(endpoint, options, wake, open)?;
loop {
    let work = queue.next();
    let rest = node.rest();
    if work.is_none() && !rest.is_zero() {
        // Ends early when something comes for the thread or `wake` is called.
        queue.wait(rest);
    } else if node.step(|hub| store(hub, work)).is_over {
        break;
    }
}
```

An ask of a peer that names a great many things takes many turns, see `serve_work` of `myko-peer`. So it keeps the thread for no longer than any other.

A node that catches up has the next reply here before the last one is stored. On a slow disk each vote would then wait behind one reply on its way out and one on its way back. So after a slow flush walks rest for a moment, see `rest_part`.

While the thread is kept by one piece of work, it hears nobody. Of such a time only two ticks count against a peer that owes an answer.

When the journal fails, the thread closes every connection with that cause and sends nothing more. Every later read of it, as with `Peering::with` and `Peering::peers`, answers with `Error::Stopped`, so nothing reads like a node that holds nothing. A peer dials on, and is let in once the node is opened again.

A peer that was given to `dial` is dialed whenever it is not connected. After a connection was lost the wait is `dial_first_ms`. It doubles while the dials fail. It is as at first when a dial got through, when the peer called, when this node's own addresses change, when `dial` names another address and by `nudge`.

| Clock | Starts | Starts again | A slow, lossy or frozen line | A peer that stalls |
| --- | --- | --- | --- | --- |
| `frame_ms` | In the middle of a frame | With each byte on any stream of the connection | Only one that is frozen for all of it is closed | Holds one frame for each channel, and a byte now and then keeps it. Before its proof `hello_ms` ends that |
| Idle time of the endpoint, 30 s | At the last packet | With each packet. An endpoint asks for one every 5 s | One that is frozen or loses all for so long is closed | Nothing. It must answer |
| Idle time of a path, 15 s | As above | As above | The path is given up, and the connection when it had no other. iroh allows no longer time | Nothing |
| `dial_try_ms`, `dial_ms` | With a dial | Never. The next has twice the time, up to `dial_ms` | A line that needs more than 10 s for a handshake is never connected. 0 leaves it to the endpoint | Keeps this node dialing it, and no other |
| `dial_first_ms`, `dial_most_ms` | After a dial or a loss | When there is cause to dial | It is dialed again | Nothing |
| The clock of the node's thread | With each tick | It counts two ticks at the most | Nothing | Nothing |

The program can set the idle time of the endpoint in its transport configuration.

## Strangers

`dial` tells the hub which endpoint a peer has, so that peer has a place of its own when it is the one that dials. For a peer that only dials this node, use `expect`. The first frame of a connection is checked in the task that read it, and the node's thread gives them the share of their class. Those whose first turn did not come have the same places as in the hub. Events of guests have room of their own, so they push out no other. The program hears of strangers in one `Event::TurnedAway` for each cause and tick, and the same goes to `tracing`.

What someone with many keys and addresses can still do:

- Fill the endpoint's socket. All protocols of the endpoint read from it, and the kernel drops what it has no room for, those of a named peer among them. That is the wait which is left under attack, and only a limit in front of the endpoint helps.
- Make the endpoint do handshakes, each with its memory until it is over.
- Take the places of guests with many endpoint keys. The README of `myko-peer` says what is left to other guests. `Admit::Only` ends that.

`Peering::load` tells what kept the node's thread longest.

## Options

0 is no limit in all of them.

| Option | Default | |
| --- | --- | --- |
| `peer` | | The options of `myko-peer` |
| `dial_first_ms`, `dial_most_ms` | 200 ms, 30 s | The first and the longest wait before a dial |
| `dial_try_ms`, `dial_ms` | 2 s, 10 s | How long the first dial and a later one may take. The endpoint has a limit of its own |
| `frame_ms` | 30 s | How long nothing may come in the middle of a frame |
| `window_bytes` | 1 MiB | Bytes on their way from one peer on each channel, with `transport()`. A copy brings no more than this in one round trip |
| `stranger_window_bytes` | 16 KiB | The same before its proof, with `transport()` |
| `tick_ms` | 250 ms | How often the hub looks at the clock |
| `work_ms` | 20 ms | How long the program's work goes first in a round |
| `round_ms` | 5 ms | How long peers are heard before a flush |
| `round_part` | 4 | Peers have one part of so many of the time that the program's work and the disk take in a round, if that is longer than `round_ms`. 0 is no such part, and each peer has one turn in a round |
| `rest_part` | 4 | After a round with a walk in it whose flush took longer than `slow_ms` of `myko-peer`, no walk is heard for one part of so many of that time. 0 is no rest |
| `check_threads` | 4 | Threads that check the signatures of a reply, the node's own among them. 0 is as many as the machine has |
| `events` | 1024 | Events kept for a slow reader, and as many of guests |

## Tests

`tests/connect.rs` runs nodes in one process, with peers that send garbage, too much, too little or nothing, and one that passes a proof on. `tests/strangers.rs` sends crowds, and `examples/storm.rs` measures larger ones. `tests/channels.rs` plays the streams by hand. `tests/slow.rs` copies long records over lines that are slow, lossy or far, and `MYKO_LINES_FULL=1` takes longer records and the default times. `tests/walks.rs` kills either end of a walk over a line that is slow, far and lossy, and compares both journals with a copy that nothing cut. `MYKO_WALK_KILLS` and `MYKO_WALK_ENTRIES` make it long. `tests/fair.rs` and `tests/turns.rs` have peers send without end. `tests/stepped.rs` has a thread with work of its own step the node. In all of these the one half of the nodes has a thread of its own and the other half is stepped, and `MYKO_DRIVER=own` or `caller` has all of them do the same. `tests/write_wait.rs` prints how long a write waits beside a peer. `tests/redial.rs` takes the waits before a dial. `tests/soak.rs` runs processes that write while they are killed, stopped and cut from each other. `MYKO_SOAK_SECONDS` and `MYKO_SOAK_NODES` make it long. `examples/measure.rs` prints how soon a write shows and what peers cost. `examples/behind.rs` copies a journal from one process to another over a line with lag and a rate, and prints what the copy, the votes meanwhile and the memory cost. `examples/votes.rs` prints how long a short ask takes beside live values, walks and guests.
