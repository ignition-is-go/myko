# myko-peer

What two Myko nodes say to each other, over any connection that carries frames in order on a few channels. A `Hub` owns one node and knows its connections. It opens no socket, reads no clock and starts no thread. A driver moves the bytes. `myko-iroh` is the driver for iroh. One for a WebSocket would use the same hub.

## The seam

```text
attach(link, binding, origin, dialed, now)
                                     a new connection, where its other end is, and the key that must be there if this node dialed it
received(link, channel, bytes, now)  one frame arrived
moved(link, channel, bytes, now)     so much of a frame that is not whole yet arrived
waits(link, now)                     a whole frame waits here for its turn
sent(link, channel)                  the driver is about to write the oldest frame of a channel
closed(link, now)                    the connection is gone
tick(now)                            time passed
local(work)                          the program's own work on the node
release(now) -> out, events          store what was written, then give out what may leave
longest(link)                        how long the next frame may be
class(link), class_of(origin)        whose turn on the thread it is, for `Turns`
```

A first frame can be checked anywhere with `Proved::read` and be given to `proved(link, proof, now)` instead of `received`. So the thread that owns the node checks no signature of a stranger.

A driver must give four things. Frames of one channel arrive whole and in order. The bytes of the connection are encrypted between its two ends. `binding` is 32 bytes that both ends of this connection work out and nobody else can make equal on another connection. The peer's node key is known before it is dialed.

The iroh driver takes the binding from the secret of the TLS session. A browser cannot read that secret. A WebSocket driver can hash a random value from each end with the origin that was dialed, and the server must check that origin. That is a design and is not built.

## Channels

A connection has four channels. What goes on one arrives in order. What goes on two has no order between them, so nothing on one waits for what is on another.

| Channel | What goes on it | Why it is apart |
| --- | --- | --- |
| `First` | Proofs, terms, votes, sessions, removals and their answers | It must not wait. The driver sends it before all others |
| `Live` | Values that are never stored, and the kinds of the program | There are many without end |
| `Walk` | News, the asks of walks, answers up to `short_bytes` | They keep the other roots going while one is copied |
| `Bulk` | Longer answers of walks | One can be on its way for minutes |

A fifth would not keep anything from waiting that waits now. Fewer would, as each row says. `Options::channels` gives a kind another one. A kind has one channel for all its asks and messages, so they keep their order. What goes on `First` should be short, since it goes before all else.

The driver reads the other channels only after `Out::Ready`. It gives `Out::Send` with its channel. A driver whose connection has one stream can write the number of the channel before each frame. It then has the order of that stream back, and the waits that come with it.

These things were true because there was one order. Each has a test in `tests/channels.rs`.

- **The proof comes before all else.** A frame on another channel before it closes the connection.
- **What the peer takes is known before it is asked.** Terms go on `First`, and the other channels are read after them.
- **The parts of one message follow each other.** Each channel has one message in parts at a time, and each is put together on its own.
- **A frame that is written makes room for the next.** Room is counted for each channel.
- **An answer belongs to an ask.** It does by its number, on whichever channel and in whichever order it comes.
- **A removal comes before what was written after it.** An entry names the one before it in its writer's chain, and says nothing until that one is here. A peer that a removal shuts out is sent nothing more on any channel, since the whole connection ends.
- **News comes after the answer that it adds to.** It may come first now. A root that changes while it is walked is walked again.

`Hub::on` handlers of two kinds may now run in another order than they were sent in.

## Removals

A removal goes to every connected peer that may read it, on `First`, at once. A peer that did not have it sends it on. The walks bring it to those who were not there. It is an entry like any other and is judged like one.

A removal links to what its writer wrote before it. One that comes before those entries is not kept. It comes with the walk that the news of it begins. So a removal goes ahead of all that others wrote, and does not go ahead of what its own writer wrote and the peer lacks.

## When a line is silent

A slow line is slow and not broken. An ask runs out when nothing came for `answer_ms` since it was asked. Whatever comes counts: a frame of any channel, a part, or some bytes of a frame that is not whole. An ask may be behind much that this node sends. The peer gets all that and has nothing to say yet. So a node that hears much and says nothing else sends the count of bytes that came, four times in the peer's `answer_ms`. The count is believed when it grew and is no more than was sent.

| Clock | Starts | Starts again | A slow, lossy or frozen line | A peer that stalls |
| --- | --- | --- | --- | --- |
| `answer_ms` | With an ask | Whatever comes, and a count that grew. While a frame waits for this node it stands | Only one that is frozen for all of it is closed, and dialed again | Keeps its own connection and its own asks open. It must send for that, or have been sent. What it sends in parts ends with what it announced |
| `hello_ms` | With a connection | While the proof waits for this node | The proof is some 300 bytes. A line that needs 10 s for them is closed | Has one place of a stranger for so long |
| `later_ms`, `again_*`, the lull | With `later`, a refusal or walks that bring nothing | Each time, twice as long | Nothing is closed | Is asked less. Nobody else is |
| `refresh_ms`, `seen_ms` | At the last time | Each time | Nothing is closed | Nothing |
| `limits` | With the first message | When its time is over | Messages that come together after a wait may be over the limit, and are told `later` | Nothing |
| The end of a right | Set by a statement | Never | The right ends. The clock of the node counts | Nothing |

The clocks of the connection itself are in the README of `myko-iroh`.

## Who is there

The node key is not the key of the connection. The endpoint proves its own key when the connection is made. The node then signs the binding, its end of the connection, its key and its run. The two keys can hold the same secret, and nothing relies on that.

The end that dialed proves its key first. The other end checks it, and answers with its own proof only when it lets that key in. The dialer goes on only with the key it dialed. Nothing about a root is said before both proofs.

So whoever holds the endpoint that was dialed learns the node key of the dialer. That is allowed. A node dials only an endpoint that it was given for a named node, and the connection proves that endpoint before a byte is sent. One of the two must speak first, and the dialer is the one that chose whom to speak to.

Whoever proved no key is told `refused` when it is cut off, whatever the cause. The cause is in `Event::Closed`, which the driver may count and log.

## Strangers

Keys of endpoints are free to make. So a connection that proved no node key is worth little, and none may keep a named node out.

- An endpoint has one such connection. A newer one takes the place of the older.
- All strangers share `strangers` places. When they are full, the oldest is cut off and the newcomer stays. A peer proves its key within a round trip, so it is in before the others push it out.
- The endpoint of a named peer has a place of its own. The hub knows it when the peer proved its key from there, or when the program says so with `Hub::expect`. It holds two for a peer, the one it was told and the one that was proved last. It forgets the second at a restart, and `Peer::origin` is there for a program that keeps it.

Two nodes may share an endpoint key. Each is known by its node key, and both stay connected. While both are still to prove their keys, one can push out the other, which dials again. A node in this place trusts the other as much as itself with the endpoint and with nothing about its node key.

## Whom a removal shuts out

A name says whom to ask, and does not outweigh the statements a node holds. When a removal, or the end of a grant, takes from a peer all that it might read of a root, its connection is closed with nothing more sent, and it is not asked about the root. A peer that lost all roots is refused when it connects, and `Hub::is_withdrawn` tells the driver not to dial it. This is worked out from the statements, so it holds after a restart.

What this node does not know yet it cannot act on. A write that such a peer made before it was shut out, and that nobody else holds, stays with it.

What a peer can learn:

- **Before it proved a key:** that something speaks this protocol at the endpoint. With `Admit::Only`, a key that is not let in learns no more than that.
- **With a proved key and no right:** the node's key, what it takes in one frame, and the kinds it knows. An ask about any root is answered as if the root did not exist, and no news is told.
- **With a right to a part:** when something in that part changed, when a statement about itself came, when open evidence of the root came, and when this node became sure of more of the part. It is told nothing of other changes, and no hash.
- **With a right to all of a root:** when something of it changed, with a hash of the newest entries.
- **When this node asks it:** an ask names the root and the newest entry of each chain. So only a peer that is named for the root, or that may read something of it, is asked.

## Keeping up

Each side walks every root it wants from each peer it may ask, one walk at a time for each root and peer. It starts when the connection opens, when the peer says that a root changed, when what is wanted changed, and at a slow refresh.

News says where to look and is believed in nothing else. It is an ask with an empty answer, so a lost one shows as a missing answer and the connection is closed. There is one at a time for each connection, and roots that change meanwhile are gathered for the next. A doubled or late one costs a walk that brings nothing. No peer is taken to be current. Each is asked for what it has.

The hub leaves the messages of a walk to the node. It reads the root of an ask, to judge whether the peer may still hear of it, and otherwise knows only whether a reply changed something here.

A node that copies all of a root and lacks nothing says so with a hash. News that would tell it what it has is left out. So nodes with nothing new say nothing.

## Stored first

The hub gives the node a journal that holds writes back. `release` stores all of them in one flush and only then gives out the frames. When a flush fails, every frame that waited is dropped, every connection is closed without the cause, and every later call is refused until the node is opened again. The program's own writes go to the journal at once and are not held back.

## Who may make whom wait

There are three classes. *Named* are peers that are named or may read something, and connections from where one is known to come from. *Proving* are all other connections without a proof. *Guests* proved a key, are not named and may read nothing.

| | Named | Proving | Guests |
| --- | --- | --- | --- |
| Time of the thread | 8 shares | 4 shares | 1 share |
| Places | Not limited, and nobody takes them | `strangers`. The newest stay, one for each endpoint | `guests`, and `guests_each` for one endpoint. The first stay |
| Window | `asks` of each kind, and the kinds of a channel take turns | One frame | As named, and all unknown kinds together are one |
| Memory, for each channel | `whole_bytes` in parts, `tell_bytes`, `ahead_bytes` at the driver | `hello_bytes` | `guest_bytes` in parts, no list of roots |
| Disk | Its flush is charged to its class | Nothing is written | No note of it is kept. What a handler writes is charged |

`Turns` shares the time. The class that had the least for its share goes next, so no class waits until another is empty. A class without work gives its share away and saves none up. In a class the connections take turns, one frame each, whichever channel it is on. So a connection gains nothing by using more channels.

Whoever asks decides how soon it asks again. After `later`, a refusal, or too many walks that brought nothing, it waits `again_first_ms`, and twice as long each time in a row. The peer can make that longer and never shorter. A walk that was told `later` goes on where it was. One that began anew would never end when it needs more asks than the peer allows in one time.

An ask, answer or message that is longer than a frame, or than `ahead_bytes`, goes in parts, one message at a time on each channel. A short message of another kind goes in between.

What a guest can do to other guests:

- **Take their places.** One endpoint has `guests_each` of them, whatever its node keys. Endpoint keys are free to make as well, so someone with 16 of them takes all 64 by the defaults, and keeps them for as long as it stays connected. No place is taken back. A share for each key or endpoint only makes this dearer. `Admit::Only` ends it, and so does a limit on addresses in front of the endpoint.
- **Take their time.** Guests have one share together and take turns in it. With 64 that ask without end, each has a 64th.

It can do neither to a named peer or to one that may read something. Those have places and a share of their own.

## Room for other messages

An ask, its answer and a message without an answer each name a kind. `Hub::on` adds a kind, with a `Limit` of how many one peer may send in a time. `Options::limits` sets another for any kind, walks and news among them. Over the limit an ask is answered with `later` and how long to wait, and a message is dropped. The count is kept for the peer, so a new connection does not begin anew. Each side says which kinds it knows, so it is not asked for others. One that is asked all the same answers that it does not know the kind, and the connection lives. A frame of an unknown kind is passed over. `kind` keeps names for votes, sessions and live values. None of these is built.

## Limits

All are fields of `Options`. Times are in milliseconds. 0 is no limit in every one of them.

| Option | Default | What it bounds |
| --- | --- | --- |
| `admit` | anyone with a key | Whom the node lets in |
| `hello_bytes`, `hello_ms` | 1 KiB, 10 s | The first frame, and the wait for it |
| `strangers` | 1024 | Connections without a proof. The oldest makes room |
| `limits` | none | How many asks and messages of a kind one peer may send |
| `rights` | 1000 | Pairs of a peer and a root that are looked at again at each tick, since time ends rights. Guests have as many besides |
| `guests` | 64 | Peers that are not named and may read nothing |
| `guests_each` | 4 | How many of these may come from one endpoint |
| `guest_bytes` | 64 KiB | A frame of a guest, and a message of it in parts |
| `frame_bytes` | 8 MiB | A frame of any other peer |
| `whole_bytes` | 64 MiB | A message in parts of any other peer |
| `ahead_bytes` | 256 KiB | What the driver has for one peer and channel at a time |
| `short_bytes` | 16 KiB | An answer of a walk that goes on `Walk`. A longer one goes on `Bulk`. Without a limit all go on `Walk` |
| `reply_bytes` | 256 KiB | The entries of one reply. A longer entry goes alone |
| `asks` | 8 | Open asks of each kind each way. One more closes the connection |
| `tell_bytes` | 1 MiB | Waiting messages that want no answer, for each channel |
| `answer_ms` | 30 s | How long nothing may come from a peer that owes an answer |
| `refresh_ms` | 60 s | A walk without news |
| `seen_ms` | 60 s | How often the time of a connected peer is noted |
| `again_first_ms`, `again_most_ms` | 10 ms, 1 s | The least wait of the asker. A first wait of 0 leaves it to the peer |
| `later_ms` | 60 s | The longest wait that a peer can bring about |
| `lull_after` | 8 | Walks in a row that may bring nothing before the same waits begin |
| `shares` | 8, 4, 1 | The time of each class. A class with 0 goes before all others |

An entry longer than `whole_bytes` of the asker cannot be copied to it. The program is told with `Event::Stuck`.

## Tests

`tests/channels.rs` takes the channels, removals and silence. `tests/fairness.rs` takes the table of classes. `tests/rules.rs` and `tests/strangers_and_rights.rs` take one rule at a time with a peer played by hand. `tests/hub_histories.rs` runs random histories of seven hubs with cuts, kills, failing disks, and news that is lost, doubled and moved. In half of them the channels are read in random order. `MYKO_HISTORIES` sets how many.
