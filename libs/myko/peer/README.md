# myko-peer

What two Myko nodes say to each other, over any connection that carries frames in order. A `Hub` owns one node and knows its connections. It opens no socket, reads no clock and starts no thread. A driver moves the bytes. `myko-iroh` is the driver for iroh. One for a WebSocket would use the same hub.

## The seam

```text
attach(link, binding, dialed, now)   a new connection, and the key that must be at its other end if this node dialed it
received(link, bytes, now)           one frame arrived
sent(link)                           the driver is about to write the oldest frame it was given
closed(link, now)                    the connection is gone
tick(now)                            time passed
local(work)                          the program's own work on the node
release(now) -> out, events          store what was written, then give out what may leave
longest(link)                        how long the next frame may be
```

A driver must give four things. Frames of one connection arrive whole and in order. The bytes of the connection are encrypted between its two ends. `binding` is 32 bytes that both ends of this connection work out and nobody else can make equal on another connection. The peer's node key is known before it is dialed.

The iroh driver takes the binding from the secret of the TLS session. A browser cannot read that secret. A WebSocket driver can hash a random value from each end with the origin that was dialed, and the server must check that origin. That is a design and is not built.

## Who is there

The node key is not the key of the connection. The endpoint proves its own key when the connection is made. The node then signs the binding, its end of the connection, its key and its run. The two keys can hold the same secret, and nothing relies on that.

The end that dialed proves its key first. The other end checks it, and answers with its own proof only when it lets that key in. The dialer goes on only with the key it dialed. Whoever is refused is told `refused` and no reason. Nothing about a root is said before both proofs.

What a peer can learn:

- **Before it proved a key:** that something speaks this protocol at the endpoint. With `Admit::Only`, a key that is not let in learns no more than that.
- **With a proved key and no right:** the node's key, what it takes in one frame, and the kinds it knows. An ask about any root is answered as if the root did not exist, and no news is told.
- **With a right to a part:** when something of the root changed. A peer that may read all of it is told a hash of the newest entries.
- **When this node asks it:** an ask names the root and the newest entry of each chain. So only a peer that is named for the root, or that may read something of it, is asked.

## Keeping up

Each side walks every root it wants from each peer it may ask, one walk at a time for each root and peer. It starts when the connection opens, when the peer says that a root changed, when what is wanted changed, and at a slow refresh.

News says where to look and is believed in nothing else. It is an ask with an empty answer, so a lost one shows as a missing answer and the connection is closed. There is one at a time for each connection, and roots that change meanwhile are gathered for the next. A doubled or late one costs a walk that brings nothing. No peer is taken to be current. Each is asked for what it has.

The hub does not look inside the messages of a walk. It knows only whether a reply changed something here.

A node that copies all of a root and lacks nothing says so with a hash. News that would tell it what it has is left out. So nodes with nothing new say nothing.

## Stored first

The hub gives the node a journal that holds writes back. `release` stores all of them in one flush and only then gives out the frames. When a flush fails, every frame that waited is dropped, every connection is closed with `this node stopped because its journal failed`, and every later call is refused until the node is opened again. The program's own writes go to the journal at once and are not held back.

## Room for other messages

An ask, its answer and a message without an answer each name a kind. `Hub::on` adds a kind. Each side says which kinds it knows, so it is not asked for others. One that is asked all the same answers that it does not know the kind, and the connection lives. A frame of an unknown kind is passed over. `kind` keeps names for votes, sessions and live values. None of them is built.

## Limits

All are fields of `Options`. Times are in milliseconds and 0 turns a time off.

| Option | Default | What it bounds |
| --- | --- | --- |
| `admit` | anyone with a key | Whom the node lets in |
| `hello_bytes`, `hello_ms` | 1 KiB, 10 s | The first frame, and the wait for it |
| `strangers` | 64 | Connections without a proof |
| `guests` | 64 | Peers that are not named and may read nothing |
| `guest_bytes` | 64 KiB | A frame of a guest |
| `frame_bytes` | 8 MiB | A frame of any other peer |
| `reply_bytes` | 256 KiB | The entries of one reply. A longer entry goes alone |
| `asks` | 8 | Open asks each way. One more closes the connection |
| `tell_bytes` | 1 MiB | Waiting messages that want no answer |
| `answer_ms` | 30 s | The wait for an answer |
| `refresh_ms` | 60 s | A walk without news |
| `seen_ms` | 60 s | How often the time of a connected peer is noted |
| `lull_after`, `lull_ms` | 8, 1 s | News from a peer whose last walks brought nothing |

An entry longer than `frame_bytes` of the asker cannot be copied to it. The program is told with `Event::Stuck`.

## Tests

`tests/rules.rs` takes one rule at a time with a peer played by hand. `tests/hub_histories.rs` runs random histories of seven hubs with cuts, kills, failing disks, and news that is lost, doubled and moved. `MYKO_HISTORIES` sets how many.
