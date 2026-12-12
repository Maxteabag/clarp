# Mobile wire measurements

This is an opt-in, synthetic lab. It starts its own Host with a fresh credential,
private temporary storage, direct launcher, no peers, no relay and scripted
agents. It checks the build VM and Docker daemon fingerprint and uses a pinned
Python image, read-only binary mounts and a new network namespace with loopback
only. It has no endpoint option. Its output contains counters and fixture
metadata. It does not record messages, wire payloads, tokens or user names.

Build the Host and shim through the buildbox wrapper from the repository root.
Copy the two binaries to a private fixture directory on that VM before changing
the source. Record the source commit and SHA-256 of both binaries. The same
harness works with the original and changed Hosts. Compile before measuring,
and drop the buildbox copy after the experiment.

```sh
BUILDBOX_SEED=0 buildbox-cargo . build --manifest-path server-rs/Cargo.toml \
  --release --locked -p clarp-host -p clarp-shim
```

On the pinned VM with the lab scripts and two frozen binary directories,
run these commands in the lab directory. The fixture user needs read access
to the scripts. Keep all generated evidence outside that directory.

```sh
bash fixture.sh "$BASE" > "$EVIDENCE/before.json"
bash fixture.sh "$HEAD" --mobile > "$EVIDENCE/after.json"
python3 analyze.py "$EVIDENCE/before.json" "$EVIDENCE/after.json"
bash fixture.sh "$HEAD" --mobile --loss --turns 48 > "$EVIDENCE/loss.json"
bash fixture.sh "$BASE" --frames 600 --paced > "$EVIDENCE/voice-before.json"
bash fixture.sh "$HEAD" --mobile --frames 600 --paced > "$EVIDENCE/voice-after.json"
```

## What a capture means

* The default workload seeds 32 scripted agents and 32 documents. The codec
  phase requests identical routes with identity, gzip, Brotli, zstd and
  revalidation, then opens a synthetic terminal WebSocket. The remote
  compression path is exercised via a proxy header on private loopback.
* The event stream asks for mobile chat previews, gzip and compact resume.
  The first minute measures an open, idle connection. The next minute has
  six scripted turns. Each sends one message, publishes one document, posts
  a desktop presence lease and reads a roster, document list and transcript.
  Transcript reads use the prior `latest_revision`. A final independent
  read verifies every user row and its text. Presence and document creation
  are deliberate mixed-workload traffic, not ordinary chat-only polling.
* Every recorded HTTP/1.1 request and response includes the start line,
  serialized headers, CRLFs and encoded body. A 304 has zero body bytes.
  The stream has one HTTP handshake plus individual gzip chunks, counted
  with their actual size lines and delimiters. Every completed decoded
  SSE frame is listed under its physical chunk. A gzip stream shares state,
  so compressed bytes are never assigned arbitrarily to individual events.
  Per-turn totals use arrival time within each interval. The summary shows
  exact totals and normalizes the observed duration to 60 seconds.
* WebSocket records count the actual frame header, extended length, client
  mask and payload. Voice uses a local echo stand-in and 24 kHz signed PCM16
  in both directions. Each exchange is 100 ms of sound. The first exchange
  carries extra metadata and is checked separately. `--offer` against an
  older Host checks that an ignored header leaves JSON in use. The provider
  side of the stand-in is logged separately. No provider or microphone is used.
* None of these counts includes IP, TCP, TLS, radio, relay encapsulation,
  retransmissions or device energy. Cursor completeness and verifier reads
  are distinct from the measured minute. Do not extrapolate to all users.

## Disruptions

`--loss` gives only the fixture driver network administration in its private
namespace. Both the Host and optional Swift client run without those privileges.
The driver configures 20% random loss, records actual qdisc counters, rotates
between loopback source addresses, discards selected positive receipts, then
forces 100% loss. It clears the impairment before replay, repeats all IDs and
checks the authoritative transcript. A source address change models a route
handoff. It cannot establish how a physical modem behaves.

For actual portable app admission and retry, build the test client as described
in the iOS repository's mobile simulation guide and provide `MOBILE_CLIENT`.
Use `--client --loss --turns 32` to admit messages while offline, send them
after a process restart under loss and restart twice to replay and verify.
`--observe-client` adds a counting proxy. This changes the packet-loss
experiment by adding a second loopback leg. Timeouts without a completed
response are not charged as a successful HTTP transfer.

`--client --lists` exercises the portable API client with concurrent list
mutations. With `--mobile` it corrupts a patch digest on each route and checks
the following unconditional read. The fixture must be recent enough to
support the corresponding features. A failed or partial capture is not a
measurement.

## Reading the comparisons

`python3 analyze.py before.json after.json` rejects mismatched workloads,
missing turns, inconsistent HTTP lengths, invalid frame sizes and missing
messages. Only compare complete runs. The `lists` phase excludes fixture
writes. The `repair` phase includes intentionally invalid responses on the
candidate and is reported separately. Timed-out attempts report whether
the local socket accepted the request. HTTP totals include only completed
transfers. The qdisc counters measure the impaired interval independently.

```sh
bash fixture.sh "$HEAD" --mobile --paired --agents 35 --turns 12
bash fixture.sh "$HEAD" --mobile --resume --turns 5
MOBILE_CLIENT="$CLIENT" bash fixture.sh "$HEAD" --client --lists --mobile --agents 18
MOBILE_CLIENT="$CLIENT" bash fixture.sh "$HEAD" --client --loss --turns 32
```

Paired mode alternates which request goes first, rotates through Brotli,
gzip and zstd, and verifies that both clients start with the same JSON and
validator. The paired totals use only changed responses that reconstruct
byte-identical JSON. See `proof.samples` for the order of each pair and
individual measurements. The first read after a mutation also fills the
normal response cache, so report cold-first and warm-second costs separately.

Resume mode uses three disconnected windows of the given number of turns.
The first Last-Event-ID predates the Host generation and must elicit a
truncation marker. The next two cursors are real IDs from that generation.
The driver verifies ordered nonduplicated event IDs and compares the restored
transcript with every posted message. Resume timings include reading the event
backlog and the transcript. They do not measure drawing the screen.
