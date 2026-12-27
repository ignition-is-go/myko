# myko-peer

What two Myko nodes say to each other, over any connection that carries frames in order on a few channels. A `Hub` owns one node and knows its connections. It opens no socket, reads no clock and starts no thread. A driver moves the bytes. `myko-iroh` is the driver for iroh. One for a WebSocket would use the same hub.

## The seam

```text
attach(link, binding, origin, dialed, now)
                                     a new connection, where its other end is, and the key that must be there if this node dialed it
received(link, channel, bytes, now)  one frame arrived
moved(link, channel, bytes, now)     so much of a frame that is not whole yet arrived
waits(link, channel, now)            a whole frame waits here for its turn
sent(link, channel)                  the driver is about to write the oldest frame of a channel
line(link, millis)                   how long the line takes there and back now
stored(millis)                       how long the last `flush` took
takes(link, channel)                 whether the next frame of a channel may be handed over, or waits
goes_on(link)                        an ask of a walk is not answered yet, or has room for one more reply
go_on_with(link, now)                work on that for one slice
closed(link, now)                    the connection is gone
tick(now)                            time passed
local(work)                          the program's own work on the node
lend(hands)                          who checks the signatures of a walk with the node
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

A removal goes to every connected peer that may read something of its root, on `First`, at once. It is open evidence, so each of them may read it. A peer that did not have it sends it on. The walks bring it to those who were not there. It is an entry like any other and is judged like one.

A removal links to what its writer wrote before it. One that comes before those entries is not kept. It comes with the walk that the news of it begins. So a removal goes ahead of all that others wrote, and does not go ahead of what its own writer wrote and the peer lacks.

## When an ask ends

Every ask ends, with an answer or with the connection. It ends when it comes no nearer to its answer for `answer_ms`, whatever else the peer sends. These bring it nearer:

- A part of its answer, or of the answer to an ask that left before it. A peer sends long answers of a channel in the order in which they were made, so that one is ahead in its queue. New asks do not put off the end of an old one.
- The peer says that it got more of what this node sent on the channel of the ask, up to its end. Each node says so four times in the `answer_ms` of the other while something comes. `Hearing` carries it, and nothing else stands for it.
- A frame that is here in part, or waits for its turn at the driver. It may be the answer. It counts only if it began while the ask still had time.

A line that needs more than `answer_ms` for `tell_bytes` can be cut off while messages without an answer are ahead of a long answer.

| Clock | Starts | Starts again | A slow, lossy or frozen line | A peer that stalls |
| --- | --- | --- | --- | --- |
| `answer_ms` | With an ask | When the ask comes nearer to its answer, as above | Only one on which neither the ask nor the answer moves for all of it is closed, and dialed again | Puts the end off only by sending the answer, or by taking the ask, a little at a time |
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

An ask of a walk is answered in slices. Each is one turn of the connection and is as long as `serve_work` says, counted in what is looked at and not in time. Whatever else there is gets its turn in between, so an ask that names a great many things keeps nobody else waiting, and a peer that sends such asks waits for its own. An ask is held in the bytes that it came in, and nothing else that is held grows with it, save the reply where that has to speak of each part. The bytes of a reply are put together in one go, which takes a tenth of a second for one that speaks of a million parts. While such an ask is worked on, `takes` leaves the next frames of that peer at the driver, save those on `First`, which wait only for an ask that came there. So of one peer no more is worked on than two of its longest asks. A run that waits to go on holds its ask besides, and the limit of `WALK` says how many there are.

What the node learns between two slices may be missing in the reply, and then the peer hears of it as news. A right that ended meanwhile is heeded by the next slice, and what was put together under it is dropped. A connection that ends takes its asks with it.

A source goes on with a walk by itself. The ask is of the kind `RUN`, and each reply that has more behind it names the hash of the ask that the next one answers. Both ends work that ask out from the last one and from what the reply gave. So a copy does not wait a round trip for each reply. What holds then:

- **Turns:** each reply is one turn of the connection, and the runs of a connection take turns.
- **Room:** the source makes no reply while `ahead_bytes` of the channel wait for the driver. So it holds that and one reply more, however much is missing, and a peer that does not read is given no more.
- **The line:** the asker says of each reply that it `took` it. When the line then takes `run_wait_ms` longer there and back than with one reply on it, there is a queue on the way, and the source has less on its way. The driver says how long the line takes, so a peer with a slow disk is not taken for a slow line. So a slow line is full and what must not wait does not wait behind seconds of entries.
- **The disk:** each reply is stored for itself, and a slow disk takes about as long for a long one as for a short one. So with each `took` the asker says how long the next replies should be. That is one more `reply_bytes` for each `slow_ms` that its disk takes, up to the `run_bytes` of both ends, and only while the line has room for two so long. On a line with no room for two of `reply_bytes` they are half as long. The driver tells the hub how long a flush took, with `stored`.
- **Rights and limits:** each reply is judged by what the peer may read then, and counts in `limits` as an ask.
- **Places:** a run counts as one of the `asks` until its last answer.
- **Credit:** the asker takes each reply as it takes one it asked for, so one that brings nothing costs the walk the same.
- **The end:** when the asker would ask something else, it sends `enough` and asks for itself. It does so too when other roots wait for a place and the run has brought something. The source finishes a reply of which some parts went, drops those that wait, and ends the run with `over`. A source has no more on its way than the `whole_bytes` of the asker. So once more than that came of a run after `enough`, the asker takes no other reply of it and closes the connection with `Closing::Unasked`. That limits what the source may send and not how long it takes, so a slow line can finish.
- **What is kept:** a source keeps where the next reply begins and those newest entries of the asker that it still needs, and not the whole ask. So one `took` costs what the reply to it costs.

A peer that does not know the kind is asked for each reply.

The hub leaves the messages of a walk to the node. It knows whether a reply changed something here, and how the walk ended:

| End | What follows |
| --- | --- |
| `Through` | The next walk waits for news, a change here or the refresh. When an earlier walk began the last pass, one more follows at once, since this one speaks of what the peer held then |
| `RoomTooSmall`, `ReadingTooSmall` | `Event::TooSmall` names the peer, the root, the setting and what to set it to. It is said once for each number. The next walk waits as above. It also begins when `Hub::set_walk_limits` changes a setting, and when something that the peer gave before is believed by now, since that gives room back. A fault that the peer showed before stands. When this node lacks something of the root and there was no room, `Node::gaps` has `Gap::NoRoom` beside it |
| `Slow` | One more follows at once if the next begins further on than this one did, and if this one left fewer of the numbers that a receipt names than the last slow one. Otherwise as above, and also when `Hub::set_walk_limits` changes a setting. So a peer that takes back what it said, or says nothing, is not walked again without a pause. `Event::Slow` names the peer, the root, how many numbers the walk got through, how many are left, and the `walk_idle` that gets one walk to the end. It is said once for each place that the walks came to |
| `BrokenOff` | One more follows at once if this one brought an entry, or if it went on where an earlier one was cut. That one begins at the start and can say that it is through. Otherwise as above |
| `Refused` | As above |
| `Fault` | The peer is not asked about the root again on this connection. Its other roots go on, it is answered as before, and other peers are asked. `Event::AtFault` says so, and `Peer::faults` names the root and the fault until a later walk of it from this peer comes to its end |

A new connection begins without that. So a peer that lost data in a crash, or was mended, comes back by connecting.

Where a walk goes on, and what a source gave that is not believed, is kept by the node with the source. So a walk that a lost connection cut goes on after the last reply that was stored. Such a note is nothing that a walk brought. An entry that was stored is, and so are numbers that a slow walk got through for good.

A node that copies all of a root and lacks nothing says so with a hash. News that would tell it what it has is left out. So nodes with nothing new say nothing.

## Stored first

The hub gives the node a journal that holds writes back. `release` stores all of them in one flush and only then gives out the frames. When a flush or a read fails, every frame that waited is dropped, every connection is closed with `Closing::Stopped`, and every later call is refused until the node is opened again. A peer that proved its key is told that cause. It is never told that there is nothing new. The program's own writes go to the journal at once and are not held back.

## Who may make whom wait

There are three classes. *Named* are peers that are named or may read something, and connections from where one is known to come from. *Proving* are all other connections without a proof. *Guests* proved a key, are not named and may read nothing.

| | Named | Proving | Guests |
| --- | --- | --- | --- |
| Time of the thread | 8 shares | 4 shares | 1 share |
| Places | Not limited, and nobody takes them | `strangers`. The newest stay, one for each endpoint | `guests`, and `guests_each` for one endpoint. A newcomer takes the place of the one that was of no use for longest |
| Window | `asks` of each kind, and the kinds of a channel take turns | One frame | As named, and all unknown kinds together are one |
| Memory | `whole_bytes` in parts, for all channels together. `tell_bytes` and `ahead_bytes` at the driver, for each channel | `hello_bytes` | `guest_bytes` in parts, no list of roots |
| Disk | Its flush is charged to its class | Nothing is written | No note of it is kept. What a handler writes is charged |

`Turns` shares the time. The class that had the least for its share goes next, so no class waits until another is empty. A class without work gives its share away and saves none up. In a class the connections take turns, one frame each, whichever channel it is on. A driver gives a connection one turn in a round, so it gains nothing by using more channels. `Channel::First` goes ahead of its own others in that turn.

Whoever asks decides how soon it asks again. After `later`, a refusal, or too many walks that brought nothing, it waits `again_first_ms`, and twice as long each time in a row. The peer can make that longer and never shorter. A walk that was told `later` goes on where it was. One that began anew would never end when it needs more asks than the peer allows in one time.

An ask, answer or message that is longer than a frame, or than `ahead_bytes`, goes in parts, one message at a time on each channel. A short message of another kind goes in between. A long one begins when it is the oldest on its channel and the peer has room for it.

What a peer announces in parts counts whole, for all channels together, against `whole_bytes`. More closes the connection, and so does an announced answer to no open ask. The sender keeps to that. What it sent counts until the peer says that it came.

When a peer may read less of a root than before and still something, the answers of walks that wait for it are replaced by `later`. It asks again and is answered by what it may read now. When the driver has such an answer already, or a part of one, the connection is closed, which drops it.

What a guest can do to other guests:

- **Take their places.** A newcomer always finds one, unless all are being answered at that moment. It takes the place of the guest that was last answered longest ago. One endpoint has `guests_each` of them, whatever its node keys, and past that its newcomers push out its own. Endpoint keys are free to make, so someone who comes again and again with new ones pushes out guests that ask nothing. They can come again as well. `Admit::Only` ends it, and so does a limit on addresses in front of the endpoint.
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
| `whole_bytes` | 64 MiB | A message in parts of any other peer, and all of them together |
| `ahead_bytes` | 256 KiB | What the driver has for one peer and channel at a time |
| `short_bytes` | 16 KiB | An answer of a walk that goes on `Walk`. A longer one goes on `Bulk`. Without a limit all go on `Walk` |
| `run_wait_ms` | 10 ms | How much longer the line may take there and back with the replies of runs on it than with one of them |
| `run_bytes` | 480 KiB | The longest reply of a run, for a peer whose disk is slow |
| `slow_ms` | 20 ms | The time a flush takes for which an asker wishes for replies longer by one more `reply_bytes` |
| `reply_bytes` | 120 KiB | The entries of one reply. A longer entry goes alone. One is taken and stored in each round, and what must not wait waits for that round. Longer ones copy faster and make votes wait longer. A reply that is cut off brings nothing, so give a line that breaks often a size it can carry in between |
| `asks` | 8 | Open asks of each kind each way. One more closes the connection |
| `tell_bytes` | 1 MiB | Waiting messages that want no answer, for each channel |
| `serve_work` | 2048 | How much of an ask of a walk is worked on in one turn, counted in parts, ids and entries that are looked at. 2048 take one or two milliseconds |
| `answer_ms` | 30 s | How long an ask may come no nearer to its answer |
| `walk_idle` | 1024 | Replies of a walk that may bring nothing believed. Then it ends, as slow, as short of a setting or with a fault |
| `walk_unproved` | 8 MiB | What is kept of one peer and root without believing it |
| `walk_reading` | 8 MiB | About what it takes to read a reply of a walk, besides its own bytes. A long reply is read and checked in slices, and each slice costs the walk as a reply does |
| `refresh_ms` | 60 s | A walk without news |
| `seen_ms` | 60 s | How often the time of a connected peer is noted |
| `again_first_ms`, `again_most_ms` | 10 ms, 1 s | The least wait of the asker. A first wait of 0 leaves it to the peer |
| `later_ms` | 60 s | The longest wait that a peer can bring about |
| `lull_after` | 8 | Walks in a row that may bring nothing before the same waits begin |
| `shares` | 8, 4, 1 | The time of each class. A class with 0 goes before all others |

An entry longer than `whole_bytes` of the asker cannot be copied to it. The program is told with `Event::Stuck`.

## Tests

`tests/channels.rs` takes the channels and removals, `tests/slices.rs` what happens while an ask is worked on, `tests/asks.rs` when an ask ends and what is held in parts, `tests/ends.rs` the ends of walks and of rights, and `tests/guests.rs` the places of guests. `tests/runs.rs` takes walks of which the source goes on by itself. `tests/fairness.rs` takes the table of classes. `tests/rules.rs` and `tests/strangers_and_rights.rs` take one rule at a time with a peer played by hand. `tests/hub_histories.rs` runs random histories of seven hubs with cuts, kills, failing disks, and news that is lost, doubled and moved. In half of them the channels are read in random order. `MYKO_HISTORIES` sets how many.
