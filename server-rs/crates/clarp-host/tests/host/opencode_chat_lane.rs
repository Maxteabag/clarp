//! Issue 763. With the owner's `opencode_chat_lane` on, an OpenCode agent's first turn runs on
//! its own server while the lane starts beside it, and the turns after run on the lane's kept
//! server: no new server, each turn its own identity, a Stop that keeps the server, a turn
//! that lives through a Host restart, a server that dies under a turn, and a changed
//! configuration that starts a new lane. Issue 784: words sent while a lane turn runs are read
//! into it; words it has not read when it ends, or is stopped, run as a turn of their own.

use super::*;

/// A stand-in `opencode serve`, for the per-turn driver and the lane alike. Sessions are kept
/// in a file beside it, as OpenCode keeps them in its database, so a lane's server sees the
/// session another server made. A word `ask-<x>` is answered `said-ask-<x>` at once; `hold-<x>`
/// once the file `release-<x>` exists, unless the session is aborted first; a prompt of several
/// such words (messages given to a turn together) is answered word by word; `die-<x>` ends the
/// server under the turn; `compact-<x>`, once the file `release-<x>` exists, compacts the context
/// as OpenCode does by itself (its summary held until `summarized-<x>` exists) and then answers
/// `said-compact-<x>`, with any steers stored meanwhile (`+<word>`); `compactq-<x>` is the same,
/// but its answer's start is never told, and with the file `pause-<x>` it waits after its message
/// to go on until `answer-<x>` exists; a steer `after-<x>` or `tardy-<x>` is never answered there,
/// and OpenCode stores `tardy-<x>` only after its message to go on, though its post answered at
/// once. Every user message is told as it is stored, as OpenCode tells it. The first prompt any server is given writes OpenCode's own files into
/// the global configuration folder, as OpenCode does on its first start. A prompt's user message is named in OpenCode's ascending form. A prompt
/// that names its `messageID` is a steer: it is stored, and the steers stored since the last
/// answer are read together at the turn's next step, as OpenCode reads them: one answer, whose
/// parent is the last of them, says `said-<word>+<word>...`. Not so a word `late-<x>`, which the
/// turn never reads, or `race-<x>`, which reached it as its run ended: as OpenCode does, it starts
/// a run of its own for that right after the run's idle, so that idle is stale when the lane reads
/// it, and it refuses to delete a message while a run goes on; `done-<x>` is the same, but that
/// run has answered before the lane reads the stale idle, and only its events are still to come;
/// `skew-<x>` is never read, and a message stored before it has an id that sorts after it, with an
/// answer (a clock that stepped back between them); `lost-<x>` has such a message before it too,
/// and is read and answered, but the event of its answer's start is lost; `slow-<x>` comes as the run ends, with an order as wrong as
/// skew's: the session goes idle, asks a permission whose answer takes 6.5 s, and starts a run for
/// it, which stores its answer only after that; `flaky-<x>` is `lost-<x>` whose session fails the
/// second read of its messages after it (the first recheck's), `broken-<x>` is `skew-<x>` whose
/// session fails the second and third; `wrap-<x>` comes as the run ends, and a run of its own
/// compacts the context and answers OpenCode's own message to go on, all of it stored and none of
/// its events told. The session lists its stored messages in the order it stored them. It tells the sessions that run (`/session/status`) and a session's answers, each with the
/// message it answers. While the file `slow-delete` exists a delete takes two seconds. A word
/// `refused-<x>` is refused as a provider refuses an account out of free usage: a retry OpenCode
/// announces, until the session is aborted. A steer `quiet-<x>` is read and answered at the next
/// step as `hold-<x>` is, but the event of its answer's start is lost (issue 933); a steer
/// `stuck-<x>` is never read, and its delete fails (500); a steer `unstored-<x>` is accepted (its
/// post answers at once) and never stored, so it is never read and its delete finds nothing; a
/// steer `afterstop-<x>` is stored and not read at a step, and an answer to it is stored and told
/// only as the session is aborted (an answer to later words, told after a Stop). Each step's word is noted as it begins.
/// While the file `locked-turn-once` exists, the first
/// server a turn of its own starts ends before it listens, its database locked, and while
/// `locked-once` exists the first server a lane starts does. A session keeps the folder it was
/// made in (the one asked for, or the one the file `session-folder` names). Its events go only to
/// listeners for that folder. Requests are noted in files beside the server.
const SERVE: &str = r#"#!/usr/bin/env python3
import base64, json, os, queue, random, re, string, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

root = Path(__file__).resolve().parent
def note(name, text):
    with (root / name).open("a") as f:
        f.write(text + "\n")
if "--version" in sys.argv:
    print("1.18.33"); sys.exit(0)
assert sys.argv[1:] == ["serve", "--hostname", "127.0.0.1", "--port", "0"], sys.argv
# While the file locked-turn-once exists, the first server a turn of its own starts (its driver is
# `opencode-turn`) ends at once, as OpenCode does when another server holds its database, and the
# file goes. The file locked-once does the same for the first server a lane starts
# (`opencode-lane`).
turn_locked = root / "locked-turn-once"
lane_locked = root / "locked-once"
if turn_locked.exists() or lane_locked.exists():
    try:
        parent = Path(f"/proc/{os.getppid()}/cmdline").read_bytes().split(b"\0")
    except OSError:
        parent = []
    locked = (turn_locked if turn_locked.exists() and b"opencode-turn" in parent
              else lane_locked if lane_locked.exists() and b"opencode-lane" in parent
              else None)
    if locked is not None:
        locked.unlink()
        note("locked", str(os.getpid()))
        sys.stderr.write("\x1b[91mError: \x1b[0mUnexpected error\n\ndatabase is locked\n")
        sys.exit(1)
pid = os.getpid()
note("starts", str(pid))
PASSWORD = os.environ["OPENCODE_SERVER_PASSWORD"]
sessions_file = root / "sessions"
listeners = []
lock = threading.RLock()
aborted = threading.Event()
count = [0]
# The steers stored and not read yet: their message and their word.
stored = []
running = [False]
# The session's messages as it stores them, in order: users' and answers, each answer with the
# message it answers.
history = []
# Reads of a session's messages since a flaky- or broken- steer was stored, and which of them fail.
reads = [0, set()]
named = [0, 0]

def ascending():
    """A message id in OpenCode's ascending form, as it names a prompt's user message."""
    ms = int(time.time() * 1000)
    if ms != named[0]:
        named[0], named[1] = ms, 0
    named[1] += 1
    tail = "".join(random.choice(string.ascii_letters + string.digits) for _ in range(14))
    return "msg_%012x%s" % ((ms * 4096 + named[1]) & 0xFFFFFFFFFFFF, tail)

def sessions():
    return sessions_file.read_text().split() if sessions_file.exists() else []

def folder_of(sid):
    """The folder a session was made in, as OpenCode keeps it."""
    folders = root / "session-folders"
    for line in (folders.read_text().splitlines() if folders.exists() else []):
        held, _, folder = line.partition(" ")
        if held == sid:
            return folder
    return None

def asked_folder(handler):
    from urllib.parse import parse_qs, urlparse
    return parse_qs(urlparse(handler.path).query).get("directory", [""])[0]

def emit(event):
    """To every stream, as OpenCode tells it: a session's events only to the streams of the folder
    it was made in."""
    props = event.get("properties", {})
    sid = props.get("sessionID") or props.get("part", {}).get("sessionID") or props.get("info", {}).get("sessionID")
    folder = folder_of(sid) if sid else None
    with lock:
        for heard, q in listeners:
            if folder is None or os.path.realpath(heard) == os.path.realpath(folder):
                q.put(event)

def part(sid, mid, **fields):
    return {"type": "message.part.updated", "properties": {"part": {"sessionID": sid, "messageID": mid, **fields}}}

def status(sid, kind):
    return {"type": "session.status", "properties": {"sessionID": sid, "status": {"type": kind}}}

def idle(sid):
    running[0] = False
    emit(status(sid, "idle"))

def step(sid, word, parent, kept=False, quiet=False):
    """One step of the turn, answering `word`: False when the session was aborted in it. `kept`:
    the answer is in the session already, and only told now. `quiet`: the answer's start is never
    told (its event is lost)."""
    count[0] += 1
    mid = f"msg_{pid}_{count[0]}"
    if not kept:
        history.append({"id": mid, "role": "assistant", "parentID": parent})
    note("began", word)
    if not quiet:
        emit({"type": "message.updated", "properties": {"info": {"id": mid, "sessionID": sid, "role": "assistant", "parentID": parent}}})
    if word.startswith("refused-"):
        # The provider refused the account (a free tier's limit): OpenCode 1.18 tells a retry with
        # an action for the user, and retries until the session is aborted.
        note("refused", word)
        emit({"type": "session.status", "properties": {"sessionID": sid, "status": {
            "type": "retry", "attempt": 1, "message": "Free usage exceeded, subscribe to Go",
            "action": {"reason": "free_tier_limit", "provider": "opencode", "title": "Free limit reached",
                       "message": "Subscribe to OpenCode Go", "label": "subscribe", "link": "https://opencode.ai/go"},
            "next": int(time.time() * 1000) + 3600000}}})
        aborted.wait(60)
        return False
    emit(part(sid, mid, id=mid + "s", type="step-start"))
    if word.startswith("die-"):
        note("died", word)
        os._exit(3)
    if word.startswith(("hold-", "quiet-")):
        x = word.split("-", 1)[1]
        (root / ("holding-" + x)).write_text("")
        end = time.monotonic() + 60
        while not (root / ("release-" + x)).exists() and time.monotonic() < end:
            if aborted.wait(0.02):
                return False
    emit(part(sid, mid, id=mid + "t", type="text", text="said-" + word, time={"end": 1}))
    emit(part(sid, mid, id=mid + "f", type="step-finish", reason="stop", cost=0, tokens={"input": 1, "output": 1}))
    note("answered", word)
    return True

def together(group):
    """What one answer to stored messages answers, and the last of them, its parent."""
    return "+".join(word for _, word in group), group[-1][0]

def waited(name):
    """Waits for the file `name` (at most 60 s): False when the session was aborted meanwhile."""
    end = time.monotonic() + 60
    while not (root / name).exists() and time.monotonic() < end:
        if aborted.wait(0.02):
            return False
    return True

def stored_user(sid, mid):
    """OpenCode stores a user message and tells it, in that order (`updateMessage`)."""
    history.append({"id": mid, "role": "user"})
    emit({"type": "message.updated", "properties": {"info": {"id": mid, "sessionID": sid, "role": "user"}}})

# Steers OpenCode stores only after a later message, though their post answered at once.
tardy = []

def compacted(sid, word):
    """As OpenCode compacts its context by itself before it answers: its own user message with
    a compaction part, its summary for itself from the compaction agent, its own message that
    tells it to go on, and the answer to that, which takes in what was stored meanwhile."""
    x = word.split("-", 1)[1]
    (root / ("holding-" + x)).write_text("")
    if not waited("release-" + x):
        return idle(sid)
    compaction = ascending()
    stored_user(sid, compaction)
    emit(part(sid, compaction, id=compaction + "c", type="compaction", auto=True))
    count[0] += 1
    mid = f"msg_{pid}_{count[0]}"
    info = {"id": mid, "sessionID": sid, "role": "assistant", "parentID": compaction,
            "mode": "compaction", "agent": "compaction", "summary": True}
    history.append(info)
    emit({"type": "message.updated", "properties": {"info": info}})
    emit(part(sid, mid, id=mid + "s", type="step-start"))
    (root / ("summarizing-" + x)).write_text("")
    if not waited("summarized-" + x):
        return idle(sid)
    summary = "\x23\x23 Objective\nSummarize conversation history to enable a coding agent to continue"
    emit(part(sid, mid, id=mid + "t", type="text", text=summary, time={"end": 1}))
    emit(part(sid, mid, id=mid + "f", type="step-finish", reason="stop", cost=0, tokens={"input": 1, "output": 1}))
    note("compacted", word)
    go_on = ascending()
    stored_user(sid, go_on)
    # A steer whose post answered before this, stored only now.
    with lock:
        late_stored, tardy[:] = list(tardy), []
    for mid in late_stored:
        stored_user(sid, mid)
    if (root / ("pause-" + x)).exists():
        (root / ("wenton-" + x)).write_text("")
        if not waited("answer-" + x):
            return idle(sid)
    # The answer takes in what was stored before its read; a steer stored after it ("after-",
    # "tardy-") is never answered here.
    with lock:
        ready = [s for s in stored if not s[1].startswith(("late-", "race-", "done-", "skew-", "slow-", "broken-", "wrap-", "after-", "tardy-", "stuck-", "afterstop-"))]
        for s in ready:
            stored.remove(s)
    step(sid, "+".join([word] + [w for _, w in ready]), go_on, quiet=word.startswith("compactq-"))
    idle(sid)

def stopped(sid):
    """The session was aborted in a step: an answer to the `afterstop-` steers stored is told only
    now, and the session goes idle."""
    with lock:
        late = [s for s in stored if s[1].startswith("afterstop-")]
        for s in late:
            stored.remove(s)
    for parent, word in late:
        count[0] += 1
        mid = f"msg_{pid}_{count[0]}"
        history.append({"id": mid, "role": "assistant", "parentID": parent})
        emit({"type": "message.updated", "properties": {"info": {"id": mid, "sessionID": sid, "role": "assistant", "parentID": parent}}})
        note("began", word)
    return idle(sid)

def run(sid, words, user):
    emit(status(sid, "busy"))
    if words[0].startswith(("compact-", "compactq-")):
        return compacted(sid, words[0])
    # Messages the Host gives a turn together are answered one after another.
    for word in words:
        if not step(sid, word, user):
            return stopped(sid)
    # All words stored meanwhile are read together at the next step, as OpenCode reads every
    # user message since its last answer: one answer, whose parent is the last of them.
    while True:
        with lock:
            ready = [s for s in stored if not s[1].startswith(("late-", "race-", "done-", "skew-", "slow-", "broken-", "wrap-", "stuck-", "afterstop-"))]
            if not ready:
                break
            for s in ready:
                stored.remove(s)
        quiet = any(word.startswith(("lost-", "flaky-", "quiet-")) for _, word in ready)
        if not step(sid, *together(ready), quiet=quiet):
            return stopped(sid)
    with lock:
        wrap = [s for s in stored if s[1].startswith("wrap-")]
        for s in wrap:
            stored.remove(s)
    if wrap:
        # Words that came as the run ended, which a run of their own took in: it compacted the
        # context first and then answered OpenCode's own message to go on, as OpenCode does. The
        # session holds all of it; none of its events reaches the lane (they were lost), and its
        # run's idle went out with the session idle.
        compaction, go_on = ascending(), ascending()
        summary = {"id": f"msg_{pid}_summary", "sessionID": sid, "role": "assistant",
                   "parentID": compaction, "mode": "compaction", "agent": "compaction", "summary": True}
        history.extend([{"id": compaction, "role": "user"}, summary, {"id": go_on, "role": "user"},
                        {"id": f"msg_{pid}_wrapped", "role": "assistant", "parentID": go_on}])
        note("answered", "+".join(word for _, word in wrap))
        idle(sid)
        # Of that run only its messages' own stored events reach the lane: its busy and its
        # answer's start were lost.
        for mid in (compaction, go_on):
            emit({"type": "message.updated", "properties": {"info": {"id": mid, "sessionID": sid, "role": "user"}}})
            if mid == compaction:
                emit({"type": "message.updated", "properties": {"info": summary}})
        return
    with lock:
        slow = [s for s in stored if s[1].startswith("slow-")]
        for s in slow:
            stored.remove(s)
    if slow:
        # Words that came as the run ended, on which message order is wrong (an id stored
        # before them sorts after them). The run's idle goes out with the session idle; then a
        # permission the lane must answer, which takes 6.5 s, with the new run's busy behind it;
        # the answer itself is stored only after that.
        running[0] = False
        emit(status(sid, "idle"))
        emit({"type": "permission.asked", "properties": {"sessionID": sid, "id": "per_slow"}})
        emit(status(sid, "busy"))
        time.sleep(8)
        running[0] = True
        step(sid, *together(slow))
        return idle(sid)
    with lock:
        racing = [s for s in stored if s[1].startswith("race-")]
        done = [s for s in stored if s[1].startswith("done-")]
        for s in racing + done:
            stored.remove(s)
    if done:
        # Words that came as the run ended, which a run of their own answered before the lane
        # reads this run's idle: the session holds that answer, and its events come after.
        word, parent = together(done)
        history.append({"id": f"msg_{pid}_done", "role": "assistant", "parentID": parent})
        running[0] = False
        emit(status(sid, "idle"))
        emit(status(sid, "busy"))
        step(sid, word, parent, kept=True)
        return emit(status(sid, "idle"))
    # The run ends; words that came as it ended start a run of their own at once.
    emit(status(sid, "idle"))
    if racing:
        emit(status(sid, "busy"))
        time.sleep(0.3)
        step(sid, *together(racing))
    idle(sid)

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a):
        pass
    def _auth(self):
        want = "Basic " + base64.b64encode(f"opencode:{PASSWORD}".encode()).decode()
        if self.headers.get("Authorization") != want:
            self.send_response(401); self.send_header("Content-Length", "0"); self.end_headers()
            return False
        return True
    def _json(self, code, value):
        raw = json.dumps(value).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)
    def do_GET(self):
        if not self._auth():
            return
        path = self.path.split("?")[0]
        if path == "/global/health":
            version = (root / "version").read_text().strip() if (root / "version").exists() else "1.18.33"
            return self._json(200, {"healthy": True, "version": version})
        if path == "/session":
            return self._json(200, [{"id": s} for s in sessions()])
        if path == "/session/status":
            return self._json(200, {s: {"type": "busy"} for s in sessions()} if running[0] else {})
        if path.startswith("/session/") and path.endswith("/message"):
            reads[0] += 1
            note("reads", "failed" if reads[0] in reads[1] else "read")
            if reads[0] in reads[1]:
                return self._json(500, {"name": "UnknownError"})
            return self._json(200, [{"info": m} for m in history[-50:]])
        if path == "/event":
            q = queue.Queue()
            with lock:
                listeners.append((asked_folder(self), q))
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            def send(event):
                raw = ("data: " + json.dumps(event) + "\n\n").encode()
                self.wfile.write(b"%x\r\n%s\r\n" % (len(raw), raw))
                self.wfile.flush()
            send({"type": "server.connected", "properties": {}})
            while True:
                try:
                    send(q.get(timeout=0.5))
                except queue.Empty:
                    send({"type": "server.heartbeat", "properties": {}})
        if path.startswith("/session/"):
            sid = path.split("/")[2]
            if sid in sessions():
                return self._json(200, {"id": sid, "directory": folder_of(sid) or ""})
            return self._json(404, {"name": "NotFoundError"})
        self._json(404, {})
    def do_POST(self):
        if not self._auth():
            return
        n = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(n)) if n else None
        path = self.path.split("?")[0]
        if path == "/session":
            sid = f"ses_{pid}"
            with sessions_file.open("a") as f:
                f.write(sid + "\n")
            # The folder it is made in: the one asked for, unless the file session-folder names
            # another (as `opencode run` took the Host's folder, issue 915).
            other = root / "session-folder"
            folder = other.read_text().strip() if other.exists() else asked_folder(self)
            with (root / "session-folders").open("a") as f:
                f.write(f"{sid} {folder}\n")
            return self._json(200, {"id": sid, "directory": folder})
        if path == "/permission/per_slow/reply":
            time.sleep(6.5)
            return self._json(200, True)
        if path.endswith("/abort"):
            note("aborts", str(pid))
            aborted.set()
            return self._json(200, True)
        if path.endswith("/prompt_async"):
            sid = path.split("/")[2]
            text = body["parts"][0]["text"]
            words = list(dict.fromkeys(re.findall(r"\b(?:ask|hold|die|late|race|done|skew|lost|slow|flaky|broken|compact|compactq|wrap|after|tardy|refused|quiet|stuck|unstored|afterstop)-[a-z0-9]+", text)))
            word = words[0]
            if "messageID" in body:
                note("steered", f"{pid} {body['messageID']} {word} {'busy' if running[0] else 'idle'}")
                if word.startswith("unstored-"):
                    self.send_response(204); self.send_header("Content-Length", "0"); self.end_headers()
                    return
                with lock:
                    if word.startswith(("flaky-", "broken-")):
                        # The idle's read goes through; the recheck's (and for broken-, the one
                        # after it too) fails.
                        reads[0], reads[1] = 0, {2} if word.startswith("flaky-") else {2, 3}
                    if word.startswith(("skew-", "slow-", "lost-", "broken-")):
                        # A message stored before these words with an id that sorts after them,
                        # and its answer: what a clock that stepped back between them makes.
                        ahead = "msg_ffffffffffff" + "".join(random.choice(string.ascii_letters) for _ in range(14))
                        history.append({"id": ahead, "role": "user"})
                        history.append({"id": f"msg_{pid}_ahead", "role": "assistant", "parentID": ahead})
                    if word.startswith("tardy-"):
                        tardy.append(body["messageID"])
                    else:
                        stored_user(sid, body["messageID"])
                    stored.append((body["messageID"], word))
                self.send_response(204); self.send_header("Content-Length", "0"); self.end_headers()
                return
            # As OpenCode does on its first start: its default configuration, its plugins'
            # package file and its .gitignore, in the global configuration folder.
            config = os.environ.get("XDG_CONFIG_HOME", "")
            own = Path(config) / "opencode"
            if config and not (own / "package.json").exists():
                own.mkdir(parents=True, exist_ok=True)
                (own / "opencode.jsonc").write_text('{\n  "$schema": "https://opencode.ai/config.json"\n}')
                (own / "package.json").write_text('{"dependencies": {"@opencode-ai/plugin": "1.18.33"}}')
                (own / ".gitignore").write_text("node_modules\npackage.json\npackage-lock.json\nbun.lock\n.gitignore\n")
            token_file = os.environ.get("CLARP_PROVIDER_TURN_FILE", "")
            token = os.environ.get("CLARP_PROVIDER_TURN") or (Path(token_file).read_text() if token_file else "")
            for each in words:
                note("turns", f"{pid} {sid} {each}")
            note("tokens", token)
            aborted.clear()
            running[0] = True
            user = ascending()
            with lock:
                stored_user(sid, user)
            threading.Thread(target=run, args=(sid, words, user), daemon=True).start()
            self.send_response(204); self.send_header("Content-Length", "0"); self.end_headers()
            return
        self._json(200, True)
    def do_DELETE(self):
        if not self._auth():
            return
        parts = self.path.split("?")[0].split("/")
        if len(parts) != 5 or parts[3] != "message":
            return self._json(404, {})
        note("deleting", parts[4])
        if (root / "slow-delete").exists():
            time.sleep(2)
        if running[0]:
            return self._json(409, {"name": "SessionBusyError"})
        if any(s[0] == parts[4] and s[1].startswith("stuck-") for s in stored):
            return self._json(500, {"name": "UnknownError"})
        with lock:
            found = [s for s in stored if s[0] == parts[4]] or [m for m in history if m["id"] == parts[4]]
            stored[:] = [s for s in stored if s[0] != parts[4]]
            history[:] = [m for m in history if m["id"] != parts[4]]
        if not found:
            return self._json(404, {"name": "NotFoundError"})
        note("deleted", parts[4])
        return self._json(200, True)

server = ThreadingHTTPServer(("127.0.0.1", 0), H)
print(f"opencode server listening on http://127.0.0.1:{server.server_address[1]}", flush=True)
server.serve_forever()
"#;

struct World {
    place: Place,
    world: Vec<(String, String)>,
}

fn world(name: &str, settings: &str) -> World {
    let place = Place::new(name);
    let root = place.root.clone();
    let program_path = root.join("opencode");
    program(&program_path, SERVE);
    let config = root.join("config");
    std::fs::create_dir_all(config.join("clarp-host")).unwrap();
    std::fs::write(
        config.join("clarp-host/config.toml"),
        format!("opencode_chat_lane = true\n{settings}"),
    )
    .unwrap();
    let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let world = vec![
        ("CLARP_OPENCODE_PROGRAM".to_owned(), text(&program_path)),
        ("CLARP_OPENCODE_LIVE".to_owned(), "1".to_owned()),
        ("XDG_CONFIG_HOME".to_owned(), text(&config)),
        ("XDG_DATA_HOME".to_owned(), text(&root.join("data"))),
    ];
    World { place, world }
}

impl World {
    fn host(&self) -> Host {
        let world: Vec<(&str, &str)> = self
            .world
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        self.place.start_in("", &[], &world)
    }

    fn noted(&self, name: &str) -> String {
        std::fs::read_to_string(self.place.root.join(name)).unwrap_or_default()
    }

    fn lines(&self, name: &str) -> Vec<String> {
        self.noted(name).lines().map(str::to_owned).collect()
    }

    /// The server each turn ran on, in order.
    fn servers(&self) -> Vec<String> {
        self.lines("turns")
            .iter()
            .map(|line| line.split(' ').next().unwrap_or_default().to_owned())
            .collect()
    }

    fn setting(&self, text: &str) {
        std::fs::write(self.place.root.join("config/clarp-host/config.toml"), text).unwrap();
    }

    /// A new agent of `backend`, and the socket its lane answers on.
    fn agent(&self, host: &Host, session: &str, backend: &str) -> std::path::PathBuf {
        let made = host.post(
            "/agents",
            json!({"name": session, "session": session, "backend": backend, "cwd": self.place.root.join("work")}),
        );
        assert_eq!(made["session"], session, "{made}");
        let id = host.get("/agents/snapshot")["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|agent| agent["session"] == session)
            .unwrap()["agent_id"]
            .as_str()
            .unwrap()
            .to_owned();
        self.place.root.join("run").join(format!("{id}-ocl.sock"))
    }
}

/// The lane lines of each of the agent's turn spools that are there now: the agent is told by its
/// lane's socket (`<agent>-ocl.sock`).
fn lane_lines(world: &World, socket: &std::path::Path) -> Vec<Vec<Value>> {
    let name = socket.file_name().unwrap().to_string_lossy();
    let agent = name.strip_suffix("-ocl.sock").unwrap();
    let spools = world
        .place
        .root
        .join("data/agents")
        .join(agent)
        .join("spool");
    std::fs::read_dir(spools)
        .into_iter()
        .flatten()
        .flatten()
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .map(|text| {
            text.lines()
                .filter_map(|row| serde_json::from_str::<Value>(row).ok())
                .filter(|row| row["s"] == "out")
                .filter_map(|row| serde_json::from_str::<Value>(row["d"].as_str()?).ok())
                .filter(|line| {
                    line["type"]
                        .as_str()
                        .is_some_and(|kind| kind.starts_with("steer.") || kind.starts_with("turn."))
                })
                .collect()
        })
        .collect()
}

/// The steers the server stored: its pid, the message the lane named, the word, and whether the
/// session was busy then.
fn steers(world: &World) -> Vec<Vec<String>> {
    world
        .lines("steered")
        .iter()
        .map(|line| line.split(' ').map(str::to_owned).collect())
        .collect()
}

/// The words each prompt of a turn of its own asked, in order.
fn prompted(world: &World) -> Vec<String> {
    world
        .lines("turns")
        .iter()
        .map(|line| line.rsplit(' ').next().unwrap_or_default().to_owned())
        .collect()
}

/// A message the lane named in OpenCode's ascending form: `msg_`, twelve hex digits, fourteen
/// letters and digits.
fn lane_named(message: &str) -> bool {
    message.strip_prefix("msg_").is_some_and(|rest| {
        rest.len() == 26
            && rest[..12].bytes().all(|b| b.is_ascii_hexdigit())
            && rest[12..].bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// What a lane answers one request with, or `None` when no lane answers on the socket.
fn lane_said(socket: &std::path::Path, op: &str) -> Option<Value> {
    let mut stream = std::os::unix::net::UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    writeln!(stream, "{}", json!({ "op": op })).ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

fn lane_state(socket: &std::path::Path) -> Option<Value> {
    lane_said(socket, "inspect")
        .filter(|said| said["ok"] == true)
        .map(|said| said["state"].clone())
}

/// Asks every lane of a place to leave when the test ends.
struct Lanes(std::path::PathBuf);

impl Drop for Lanes {
    fn drop(&mut self) {
        let Ok(entries) = std::fs::read_dir(self.0.join("run")) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.to_string_lossy().ends_with("-ocl.sock") {
                let _ = lane_said(&path, "retire");
            }
        }
    }
}

fn answers(host: &Host, session: &str, text: &str) -> usize {
    host.conversation(session)
        .iter()
        .filter(|(role, said)| role == "assistant" && said == text)
        .count()
}

/// Sends `word` and waits for its answer and the end of its turn.
fn asked(host: &Host, session: &str, word: &str) {
    host.send(session, word, word);
    let answer = format!("said-{word}");
    wait_for(&answer, || answers(host, session, &answer) == 1);
    wait_for("the turn to end", || host.state(session) == "done");
}

/// The agent's lane is up and holds no claim.
fn lane_ready(socket: &std::path::Path) {
    wait_for("the lane to be ready", || {
        lane_state(socket).is_some_and(|state| state["available"] == true)
    });
}

#[test]
fn opencode_turns_after_the_first_run_on_one_kept_server() {
    for backend in ["opencode", "deepseek"] {
        let world = world(&format!("opencode-lane-{backend}"), "");
        let _lanes = Lanes(world.place.root.clone());
        std::fs::create_dir_all(world.place.root.join("work")).unwrap();
        let host = world.host();
        let socket = world.agent(&host, "keeper", backend);

        // No turn waits for a lane: the first runs on its own server, the lane starts beside it.
        asked(&host, "keeper", "ask-one");
        lane_ready(&socket);
        let lane_pid = lane_state(&socket).unwrap()["pid"].to_string();
        assert_eq!(
            world.lines("starts").len(),
            2,
            "the turn's server and the lane's"
        );
        let first = world.servers()[0].clone();
        assert_ne!(first, lane_pid, "the first turn ran on its own server");

        // The turns after run on the lane's server, in the same session, each with its own
        // identity; no server is started for them.
        asked(&host, "keeper", "ask-two");
        asked(&host, "keeper", "ask-three");
        assert_eq!(world.lines("starts").len(), 2);
        let servers = world.servers();
        assert_eq!(
            servers[1..],
            [lane_pid.clone(), lane_pid.clone()],
            "{servers:?}"
        );
        let sessions: Vec<_> = world
            .lines("turns")
            .iter()
            .map(|line| line.split(' ').nth(1).unwrap().to_owned())
            .collect();
        assert!(sessions.iter().all(|s| *s == sessions[0]), "{sessions:?}");
        let tokens = world.lines("tokens");
        assert_eq!(tokens.len(), 3, "{tokens:?}");
        assert!(tokens.iter().all(|t| !t.is_empty()), "{tokens:?}");
        assert_ne!(tokens[1], tokens[2], "each lane turn has its own identity");
        let state = lane_state(&socket).unwrap();
        assert_eq!(state["thread"], sessions[0].as_str());
        assert!(state["memory_bytes"].as_u64().unwrap_or(0) > 0, "{state}");

        // The agent's own configuration changed in its words: the next turn runs on its own
        // server while a new lane starts, and the one after on the new lane.
        std::fs::write(world.place.root.join("work/opencode.json"), "{\"a\":1}").unwrap();
        asked(&host, "keeper", "ask-four");
        lane_ready(&socket);
        let new_pid = lane_state(&socket).unwrap()["pid"].to_string();
        assert_ne!(new_pid, lane_pid, "a new lane for the new configuration");
        asked(&host, "keeper", "ask-five");
        assert_eq!(world.servers().last().unwrap(), &new_pid);

        // Switched off: the turn runs on its own server, and the lane lets the session go.
        world.setting("opencode_chat_lane = false\n");
        asked(&host, "keeper", "ask-six");
        let last = world.servers().last().unwrap().clone();
        assert_ne!(last, new_pid);
        assert_eq!(answers(&host, "keeper", "said-ask-six"), 1);
    }
}

#[test]
fn a_stop_on_the_lane_aborts_the_turn_and_keeps_the_server() {
    let world = world("opencode-lane-stop", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "stopper", "opencode");
    asked(&host, "stopper", "ask-first");
    lane_ready(&socket);
    let lane_pid = lane_state(&socket).unwrap()["pid"].to_string();

    host.send("stopper", "hold-stop", "hold");
    wait_for("the held turn", || {
        world.place.root.join("holding-stop").exists()
    });
    let began = Instant::now();
    host.post("/stop", json!({"session": "stopper"}));
    wait_for("the turn to end interrupted", || {
        host.state("stopper") == "interrupted"
    });
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(world.lines("aborts"), [lane_pid.as_str()]);
    assert_eq!(answers(&host, "stopper", "said-hold-stop"), 0);
    assert_eq!(
        lane_state(&socket).unwrap()["pid"].to_string(),
        lane_pid,
        "the server is kept"
    );

    asked(&host, "stopper", "ask-after");
    assert_eq!(world.servers().last().unwrap(), &lane_pid);
    assert_eq!(world.lines("starts").len(), 2);
}

#[test]
fn a_lane_turn_lives_through_a_host_restart_and_is_answered_once() {
    let world = world("opencode-lane-restart", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "keeper", "opencode");
    asked(&host, "keeper", "ask-first");
    lane_ready(&socket);
    let lane_pid = lane_state(&socket).unwrap()["pid"].to_string();

    host.send("keeper", "hold-up", "up");
    wait_for("the held turn", || {
        world.place.root.join("holding-up").exists()
    });
    host.kill();
    let host = world.host();
    wait_for("the turn rejoined", || host.state("keeper") == "thinking");
    std::fs::write(world.place.root.join("release-up"), "").unwrap();
    wait_for("the answer given after the restart", || {
        answers(&host, "keeper", "said-hold-up") == 1
    });
    wait_for("that turn to end", || host.state("keeper") == "done");

    // The held turn ran on the lane. The new Host listens elsewhere, so what the lane's server
    // was started with names the old Host: the next turn runs on its own server while a lane
    // for the new Host starts, and nothing came twice.
    asked(&host, "keeper", "ask-last");
    assert_eq!(answers(&host, "keeper", "said-hold-up"), 1);
    assert_eq!(world.servers()[1], lane_pid);
    assert_eq!(
        world
            .lines("answered")
            .iter()
            .filter(|w| *w == "hold-up")
            .count(),
        1
    );
}

#[test]
fn a_server_that_dies_under_a_lane_turn_fails_that_turn_once_and_the_next_runs() {
    let world = world("opencode-lane-died", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "fragile", "opencode");
    asked(&host, "fragile", "ask-first");
    lane_ready(&socket);

    host.send("fragile", "die-now", "die");
    wait_for("the server to die", || {
        world.noted("died").contains("die-now")
    });
    wait_for("the turn to end", || {
        host.state("fragile") != "thinking" && host.state("fragile") != "tool"
    });
    let failed = || {
        host.turns("fragile")
            .into_iter()
            .filter(|row| row["turn"]["status"] == "failed")
            .count()
    };
    wait_for("the turn to fail", || failed() == 1);
    wait_for("the lane to have left", || lane_state(&socket).is_none());

    // The next turn runs on its own server and is answered; a new lane starts beside it.
    asked(&host, "fragile", "ask-after");
    assert_eq!(failed(), 1, "{:?}", host.turns("fragile"));
    assert_eq!(
        world
            .lines("turns")
            .iter()
            .filter(|l| l.ends_with("die-now"))
            .count(),
        1
    );
    lane_ready(&socket);
}

#[test]
fn a_server_of_another_line_is_never_kept() {
    let world = world("opencode-lane-version", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    std::fs::write(world.place.root.join("version"), "2.1.2").unwrap();
    let host = world.host();
    let socket = world.agent(&host, "old", "opencode");
    asked(&host, "old", "ask-one");
    asked(&host, "old", "ask-two");
    assert!(lane_state(&socket).is_none(), "no lane for a 2.x server");
    // Every turn ran on its own server.
    let servers = world.servers();
    assert_ne!(servers[0], servers[1]);
}

#[test]
fn a_turn_whose_lane_cannot_be_worked_out_runs_on_its_own_server() {
    let world = world("opencode-lane-unread", "");
    let _lanes = Lanes(world.place.root.clone());
    // More of a project's OpenCode folder than the lane reads at each turn: no lane is kept for
    // the agent, and every turn runs on its own server, answered as before (review of #783).
    let folder = world.place.root.join("work/.opencode/agents");
    std::fs::create_dir_all(&folder).unwrap();
    for n in 0..501 {
        std::fs::write(folder.join(format!("a{n}.md")), "x").unwrap();
    }
    let host = world.host();
    let socket = world.agent(&host, "unread", "opencode");
    asked(&host, "unread", "ask-one");
    asked(&host, "unread", "ask-two");
    assert!(
        lane_state(&socket).is_none(),
        "no lane for an unread folder"
    );
    let servers = world.servers();
    assert_eq!(servers.len(), 2, "{servers:?}");
    assert_ne!(servers[0], servers[1]);
}

/// The turns that started OpenCode without a lane in the last hour, as the apps read them.
fn cold(host: &Host) -> u64 {
    host.get("/lane-settings")["cold_starts_last_hour"]["tools"]["opencode"]
        .as_u64()
        .unwrap_or(0)
}

impl World {
    /// OpenCode's login file, as a seat switch or a refreshed token writes it.
    fn login(&self, said: &Value) {
        let dir = self.place.root.join("data/opencode");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), said.to_string()).unwrap();
    }

    /// An agent whose second turn ran on its lane: the lane's server, and the socket.
    fn on_lane(&self, host: &Host, session: &str) -> (String, std::path::PathBuf) {
        let socket = self.agent(host, session, "opencode");
        asked(host, session, "ask-one");
        lane_ready(&socket);
        asked(host, session, "ask-two");
        let lane = lane_state(&socket).unwrap()["pid"].to_string();
        assert_eq!(
            self.servers().last(),
            Some(&lane),
            "the second turn ran on the lane"
        );
        assert_eq!(
            self.lines("starts").len(),
            2,
            "the first turn's server and the lane's"
        );
        (lane, socket)
    }
}

/// Issue 857. A seat switch, or a refreshed token, rewrites `auth.json`, and the lane's digest
/// moved with it: the next turn ran on its own server, a cold start. Where the login alone
/// changed, the turn now starts the new lane itself and runs on it: one server started, the
/// lane's, and no turn without a lane. Any other change runs the turn on its own server, as
/// before.
#[test]
fn a_changed_login_starts_the_new_lane_as_the_turn() {
    let world = world("opencode-login-swap", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    world.login(&json!({"openai": {"type": "api", "key": "k1"}}));
    let host = world.host();
    let (first, socket) = world.on_lane(&host, "swapper");
    let cold_before = cold(&host);

    // Another account.
    world.login(&json!({"anthropic": {"type": "oauth", "refresh": "r2", "access": "a2"}}));
    asked(&host, "swapper", "ask-three");
    assert_eq!(
        world.lines("starts").len(),
        3,
        "one server started: the lane's"
    );
    let second = lane_state(&socket).unwrap()["pid"].to_string();
    assert_ne!(second, first, "a lane on the new login");
    assert_eq!(world.servers().last(), Some(&second), "the turn ran on it");
    assert_eq!(cold(&host), cold_before, "no turn without a lane");

    // A refreshed token of the same account: the same.
    world.login(&json!({"anthropic": {"type": "oauth", "refresh": "r2", "access": "a3"}}));
    asked(&host, "swapper", "ask-four");
    assert_eq!(world.lines("starts").len(), 4);
    let third = lane_state(&socket).unwrap()["pid"].to_string();
    assert_ne!(third, second);
    assert_eq!(world.servers().last(), Some(&third));
    assert_eq!(cold(&host), cold_before);
    let sessions: Vec<_> = world
        .lines("turns")
        .iter()
        .map(|line| line.split(' ').nth(1).unwrap().to_owned())
        .collect();
    assert!(sessions.iter().all(|s| *s == sessions[0]), "{sessions:?}");

    // The agent's configuration changed, not the login: the turn runs on its own server and
    // the lane is started beside it, as before.
    std::fs::write(world.place.root.join("work/opencode.json"), "{\"a\":1}").unwrap();
    asked(&host, "swapper", "ask-five");
    let own = world.servers().last().unwrap().clone();
    assert_ne!(own, third, "the turn ran on its own server");
    assert_eq!(cold(&host), cold_before + 1);
    lane_ready(&socket);
    let beside = lane_state(&socket).unwrap()["pid"].to_string();
    assert_ne!(beside, own);
    assert_ne!(beside, third);
}

/// Issue 857. Where no lane may start under the new login (no place within the limits), the
/// turn runs on its own server, as before: tried once, never again.
#[test]
fn a_changed_login_with_no_place_for_a_lane_runs_the_turn_on_its_own_server() {
    let world = world("opencode-login-swap-full", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    world.login(&json!({"openai": {"type": "api", "key": "k1"}}));
    let host = world.host();
    let (lane, socket) = world.on_lane(&host, "crowded");
    let cold_before = cold(&host);
    // Too little memory for any lane: none may start now.
    world.setting("opencode_chat_lane = true\nlane_limits = \"fixed\"\nlane_memory_mb = 1\n");
    world.login(&json!({"openai": {"type": "api", "key": "k2"}}));
    asked(&host, "crowded", "ask-three");
    assert_eq!(
        world.lines("starts").len(),
        3,
        "the turn's own server alone"
    );
    let own = world.servers().last().unwrap().clone();
    assert_ne!(own, lane, "the turn ran on its own server");
    assert_eq!(cold(&host), cold_before + 1);
    assert!(lane_state(&socket).is_none(), "no lane started");
}

/// Issue 784. A message sent while a turn runs on its own server waits for a turn of its own, as
/// before. One sent while a lane turn runs its tool is posted to the busy session, read at the
/// turn's next step and answered there: one turn, the answer after the message, and the
/// steering evidence the apps read for a Codex lane.
#[test]
fn a_message_sent_while_a_lane_turn_runs_is_read_into_it_and_answered_there() {
    let world = world("opencode-lane-steer", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "steer", "opencode");

    // The first turn runs on its own server, which takes no steered words: the message sent
    // meanwhile waits, and runs as a turn of its own once the first is over.
    host.send("steer", "hold-own", "own");
    wait_for("the first turn", || {
        world.place.root.join("holding-own").exists()
    });
    let sent = host.send("steer", "ask-next", "next");
    assert_eq!(sent["queued"], true, "{sent}");
    std::fs::write(world.place.root.join("release-own"), "").unwrap();
    wait_for("both answered", || {
        answers(&host, "steer", "said-hold-own") == 1
            && answers(&host, "steer", "said-ask-next") == 1
    });
    wait_for("those turns to end", || host.state("steer") == "done");
    // Never read into the turn on its own server: no steer, no reading of it in that turn, and
    // it is the prompt of a turn of its own, after the first, answered once.
    assert!(steers(&world).is_empty(), "{:?}", steers(&world));
    assert_eq!(prompted(&world), ["hold-own", "ask-next"]);
    let rows = host.turns("steer");
    let row = |id: &str| rows.iter().find(|row| row["id"] == id).cloned().unwrap();
    let (own, next) = (row("u-own"), row("u-next"));
    assert!(next.get("read_into").is_none(), "{next}");
    assert_ne!(own["trace_id"], next["trace_id"], "{own} {next}");
    let said: Vec<String> = host
        .conversation("steer")
        .into_iter()
        .map(|(_, text)| text)
        .collect();
    assert_eq!(
        said,
        ["hold-own", "said-hold-own", "ask-next", "said-ask-next"]
    );
    lane_ready(&socket);
    let lane_pid = lane_state(&socket).unwrap()["pid"].to_string();

    // A lane turn runs its tool; the message sent meanwhile goes to the busy session.
    host.send("steer", "hold-tool", "tool");
    wait_for("the lane turn's tool", || {
        world.place.root.join("holding-tool").exists()
    });
    let sent = host.send("steer", "hold-more", "more");
    assert_eq!(sent["queued"], true, "{sent}");
    wait_for("the steer", || !steers(&world).is_empty());
    let steer = steers(&world)[0].clone();
    assert_eq!(steer[0], lane_pid, "{steer:?}");
    assert!(lane_named(&steer[1]), "{steer:?}");
    assert_eq!(steer[2..], ["hold-more", "busy"], "{steer:?}");
    // Stored, not read yet: the message is no row of the conversation.
    assert!(
        !host.turns("steer").iter().any(|row| row["id"] == "u-more"),
        "{:?}",
        host.turns("steer")
    );

    // The tool ends; the next step names the message as the one it answers, and holds.
    std::fs::write(world.place.root.join("release-tool"), "").unwrap();
    wait_for("the steered words' own step", || {
        world.place.root.join("holding-more").exists()
    });
    wait_for("the steered words read into the turn", || {
        host.turns("steer").iter().any(|row| row["id"] == "u-more")
    });
    let live = host.get("/live?session=steer");
    let read = live["turn"]["read_rows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(read.iter().any(|row| row == "u-more"), "{live}");
    let rows = host.turns("steer");
    let row = rows.iter().find(|row| row["id"] == "u-more").unwrap();
    assert_eq!(
        row["read_into"]["trace_id"], live["turn"]["turn_id"],
        "{row}"
    );
    assert!(row["read_into"]["turn"].is_u64(), "{row}");
    let lines = lane_lines(&world, &socket)
        .into_iter()
        .find(|lines| lines.iter().any(|line| line["type"] == "steer.read"))
        .unwrap();
    let kinds: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["steer.open", "steer.read"], "{lines:?}");
    assert!(
        lines[1]["id"].as_str().is_some_and(|id| !id.is_empty()),
        "{lines:?}"
    );

    std::fs::write(world.place.root.join("release-more"), "").unwrap();
    wait_for("the answer to the steered words", || {
        answers(&host, "steer", "said-hold-more") == 1
    });
    wait_for("the turn to end", || host.state("steer") == "done");
    // One turn: the steered words were never a prompt of their own, and their answer came after
    // them, after what the turn said before it read them.
    assert_eq!(prompted(&world), ["hold-own", "ask-next", "hold-tool"]);
    let said: Vec<String> = host
        .conversation("steer")
        .into_iter()
        .map(|(_, text)| text)
        .filter(|text| text.contains("-tool") || text.contains("-more"))
        .collect();
    assert_eq!(
        said,
        ["hold-tool", "said-hold-tool", "hold-more", "said-hold-more"]
    );
    assert!(world.lines("deleted").is_empty());

    // The lane is kept for the next turn.
    asked(&host, "steer", "ask-after");
    assert_eq!(world.servers().last().unwrap(), &lane_pid);
    assert_eq!(answers(&host, "steer", "said-ask-next"), 1);
}

/// Issue 784. Words the lane turn stored but never read run as a turn of their own: those it
/// took after its last step, and those a Stop caught. The lane takes them out of the session
/// first, so OpenCode never meets them twice.
#[test]
fn steered_words_a_lane_turn_never_read_run_as_a_turn_of_their_own() {
    let world = world("opencode-lane-unread-steer", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "late", "opencode");
    asked(&host, "late", "ask-first");
    lane_ready(&socket);

    // Stored after the turn's last step: the turn ends without them.
    host.send("late", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    let sent = host.send("late", "late-b", "b");
    assert_eq!(sent["queued"], true, "{sent}");
    wait_for("the steer", || steers(&world).len() == 1);
    let late = steers(&world)[0][1].clone();
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the unread words answered in a turn of their own", || {
        answers(&host, "late", "said-late-b") == 1
    });
    wait_for("that turn to end", || host.state("late") == "done");
    assert_eq!(world.lines("deleted"), [late.as_str()]);
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "late-b"]);
    assert_eq!(answers(&host, "late", "said-hold-a"), 1);

    // Caught by a Stop: OpenCode aborts the turn before its next step, and the words are taken
    // out of the session and run on their own.
    host.send("late", "hold-c", "c");
    wait_for("the held turn", || {
        world.place.root.join("holding-c").exists()
    });
    let sent = host.send("late", "ask-d", "d");
    assert_eq!(sent["queued"], true, "{sent}");
    wait_for("the steer", || steers(&world).len() == 2);
    let caught = steers(&world)[1][1].clone();
    host.post("/stop", json!({"session": "late"}));
    wait_for("the turn to end interrupted", || {
        world.lines("deleted").len() == 2
    });
    assert_eq!(world.lines("deleted")[1], caught);
    // A Stop holds what waits until the user's next message; then both run, each once.
    asked(&host, "late", "ask-e");
    wait_for("the caught words answered", || {
        answers(&host, "late", "said-ask-d") == 1
    });
    wait_for("the last turn to end", || host.state("late") == "done");
    assert_eq!(answers(&host, "late", "said-hold-c"), 0);
    assert_eq!(answers(&host, "late", "said-ask-e"), 1);
    let own = prompted(&world);
    assert_eq!(own.iter().filter(|w| *w == "ask-d").count(), 1, "{own:?}");
    assert_eq!(steers(&world).len(), 2);
}

/// Issue 933. A Stop catches three steered messages: one OpenCode read and answered, whose
/// answer's start the lane never heard; one it never read; and one never read whose delete fails.
/// The lane finds the first answered in the session's stored messages before the turn's end: it
/// is read into the stopped turn, its step ran once, and it never runs again. The second is taken
/// back. The third could not be taken back, which is no reading after a Stop: both run after the
/// Stop, once each, in the order they were sent.
#[test]
fn at_a_stop_words_opencode_answered_unheard_are_read_and_the_unread_run_once_in_order() {
    let world = world("opencode-lane-stop-read", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "seen", "opencode");
    asked(&host, "seen", "ask-first");
    lane_ready(&socket);

    host.send("seen", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    let sent = host.send("seen", "quiet-b", "b");
    assert_eq!(sent["queued"], true, "{sent}");
    wait_for("the steer", || steers(&world).len() == 1);
    // The tool ends; the next step answers the steered words, unheard by the lane, and holds.
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the steered words' own step", || {
        world.place.root.join("holding-b").exists()
    });
    for (word, id) in [("late-c", "c"), ("stuck-d", "d")] {
        let sent = host.send("seen", word, id);
        assert_eq!(sent["queued"], true, "{sent}");
    }
    wait_for("all three steered", || steers(&world).len() == 3);
    let posted: Vec<String> = steers(&world)
        .iter()
        .map(|steer| steer[1].clone())
        .collect();
    assert!(
        !host.turns("seen").iter().any(|row| row["id"] == "u-b"),
        "the lane has not heard it read"
    );

    host.post("/stop", json!({"session": "seen"}));
    // The Stop holds what was given back, so the agent is no longer busy, whatever it shows.
    wait_for("the stopped turn to end", || {
        host.get("/agents/snapshot")["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent["session"] == "seen" && agent["busy"] == false)
    });
    let rows = host.turns("seen");
    let read: Vec<&Value> = rows.iter().filter(|row| row["id"] == "u-b").collect();
    assert_eq!(read.len(), 1, "{rows:?}");
    assert!(read[0]["read_into"]["turn"].is_u64(), "{rows:?}");
    // Not deleted: OpenCode answered it. The unread one is; the stuck one's delete failed.
    assert_eq!(world.lines("deleted"), [posted[1].as_str()]);
    assert!(
        world.lines("deleting").contains(&posted[2]),
        "{:?}",
        world.lines("deleting")
    );

    host.post("/turn-queue/resume", json!({"session": "seen"}));
    wait_for("the unread words answered after the Stop", || {
        answers(&host, "seen", "said-late-c") == 1 && answers(&host, "seen", "said-stuck-d") == 1
    });
    wait_for("their turn to end", || host.state("seen") == "done");
    assert_eq!(answers(&host, "seen", "said-quiet-b"), 0);
    let began = world.lines("began");
    assert_eq!(
        began.iter().filter(|word| *word == "quiet-b").count(),
        1,
        "{began:?}"
    );
    assert_eq!(
        prompted(&world),
        ["ask-first", "hold-a", "late-c", "stuck-d"]
    );
    let said: Vec<String> = host
        .conversation("seen")
        .into_iter()
        .map(|(_, text)| text)
        .filter(|text| text.contains("-c") || text.contains("-d"))
        .collect();
    assert_eq!(
        said,
        ["late-c", "stuck-d", "said-late-c", "said-stuck-d"],
        "each once, in order"
    );
}

/// Issue 933. An answer to later steered words is no proof of earlier ones after a Stop: OpenCode
/// accepted the earlier post and never stored it, then stored and answered the later one. At the
/// Stop the later words are read; the earlier are given back and run once after it.
#[test]
fn at_a_stop_an_answer_to_later_words_does_not_read_earlier_words_never_stored() {
    let world = world("opencode-lane-stop-unstored", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "order", "opencode");
    asked(&host, "order", "ask-first");
    lane_ready(&socket);

    host.send("order", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    for (word, id) in [("unstored-b", "b"), ("quiet-c", "c")] {
        let sent = host.send("order", word, id);
        assert_eq!(sent["queued"], true, "{sent}");
    }
    wait_for("both steered", || steers(&world).len() == 2);
    let posted: Vec<String> = steers(&world)
        .iter()
        .map(|steer| steer[1].clone())
        .collect();
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the later words' own step", || {
        world.place.root.join("holding-c").exists()
    });

    host.post("/stop", json!({"session": "order"}));
    wait_for("the stopped turn to end", || {
        host.get("/agents/snapshot")["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent["session"] == "order" && agent["busy"] == false)
    });
    let rows = host.turns("order");
    let row = |id: &str| rows.iter().find(|row| row["id"] == id).cloned();
    assert!(
        row("u-c").is_some_and(|c| c["read_into"]["turn"].is_u64()),
        "{rows:?}"
    );
    // Given back, not read into the stopped turn (it may already run as a turn of its own).
    assert!(
        row("u-b").is_none_or(|b| b.get("read_into").is_none()),
        "never read: {rows:?}"
    );
    assert_eq!(world.lines("deleting"), [posted[0].as_str()]);

    host.post("/turn-queue/resume", json!({"session": "order"}));
    wait_for("the earlier words answered after the Stop", || {
        answers(&host, "order", "said-unstored-b") == 1
    });
    wait_for("their turn to end", || host.state("order") == "done");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "unstored-b"]);
    let began = world.lines("began");
    assert_eq!(
        began.iter().filter(|word| *word == "quiet-c").count(),
        1,
        "{began:?}"
    );
    assert_eq!(answers(&host, "order", "said-unstored-b"), 1);
}

/// Issue 933. After the Stop, the lane meets an answer to later steered words and assumes the
/// earlier ones read by their order, which the Host does not count after a Stop. The session holds
/// an answer to the earlier words themselves: at the Stop's idle the lane writes that reading,
/// confirmed, after its assumption, and they never run again.
#[test]
fn at_a_stop_words_assumed_read_after_it_are_read_by_their_own_stored_answer() {
    let world = world("opencode-lane-stop-assumed", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "upgrade", "opencode");
    asked(&host, "upgrade", "ask-first");
    lane_ready(&socket);

    host.send("upgrade", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    for (word, id) in [("quiet-x", "x"), ("afterstop-y", "y")] {
        let sent = host.send("upgrade", word, id);
        assert_eq!(sent["queued"], true, "{sent}");
    }
    wait_for("both steered", || steers(&world).len() == 2);
    // The earlier words' own step: answered, its start unheard by the lane, and held.
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the earlier words' own step", || {
        world.place.root.join("holding-x").exists()
    });

    host.post("/stop", json!({"session": "upgrade"}));
    wait_for("the stopped turn to end", || {
        host.get("/agents/snapshot")["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent["session"] == "upgrade" && agent["busy"] == false)
    });
    let rows = host.turns("upgrade");
    for id in ["u-x", "u-y"] {
        assert!(
            rows.iter()
                .any(|row| row["id"] == id && row["read_into"]["turn"].is_u64()),
            "{id}: {rows:?}"
        );
    }
    assert!(world.lines("deleting").is_empty());

    asked(&host, "upgrade", "ask-z");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "ask-z"]);
    let began = world.lines("began");
    assert_eq!(
        began.iter().filter(|word| *word == "quiet-x").count(),
        1,
        "{began:?}"
    );
}

/// Issue 784. Words that reach OpenCode as its run ends start a run of their own there (OpenCode
/// 1.18: `effect/runner.ts` starts a run for a prompt that finds the session idle), right after
/// the run's idle: the idle the lane reads is stale. The lane asks the session, finds it running
/// again, and keeps the turn open: the words are read into it and answered there, once, and
/// nothing is deleted.
#[test]
fn a_stale_idle_keeps_the_turn_open_for_words_opencode_runs_again() {
    let world = world("opencode-lane-race-steer", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "racer", "opencode");
    asked(&host, "racer", "ask-first");
    lane_ready(&socket);

    host.send("racer", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    let sent = host.send("racer", "race-b", "b");
    assert_eq!(sent["queued"], true, "{sent}");
    wait_for("the steer", || steers(&world).len() == 1);
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the words answered in the turn", || {
        answers(&host, "racer", "said-race-b") == 1
    });
    wait_for("the turn to end", || host.state("racer") == "done");
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    let rows = host.turns("racer");
    let row = rows.iter().find(|row| row["id"] == "u-b").unwrap();
    assert!(row["read_into"]["turn"].is_u64(), "{row}");
    let said: Vec<String> = host
        .conversation("racer")
        .into_iter()
        .map(|(_, text)| text)
        .filter(|text| text.ends_with("-a") || text.ends_with("-b"))
        .collect();
    assert_eq!(said, ["hold-a", "said-hold-a", "race-b", "said-race-b"]);
    asked(&host, "racer", "ask-after");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "ask-after"]);
    assert_eq!(answers(&host, "racer", "said-race-b"), 1);
    assert_eq!(
        world
            .lines("answered")
            .iter()
            .filter(|w| *w == "race-b")
            .count(),
        1
    );
}

/// Issue 784. A message the Host gives the turn after OpenCode's run went idle, while the lane
/// still ends that turn, is refused by the lane: it runs as a turn of its own, once.
#[test]
fn a_steer_the_lane_refuses_after_the_idle_runs_as_its_own_turn_once() {
    let world = world("opencode-lane-refused-steer", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "after", "opencode");
    asked(&host, "after", "ask-first");
    lane_ready(&socket);

    // Words the turn never reads hold the lane in its delete, after the idle, for two seconds.
    std::fs::write(world.place.root.join("slow-delete"), "").unwrap();
    host.send("after", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    host.send("after", "late-b", "b");
    wait_for("the steer", || steers(&world).len() == 1);
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the lane in its delete", || {
        !world.lines("deleting").is_empty()
    });

    // The Host still sees the turn run and gives it the message; the lane has ended the turn.
    let sent = host.send("after", "ask-c", "c");
    assert_eq!(sent["queued"], true, "{sent}");
    let status = || {
        host.get("/turn-queue?session=after")["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "c")
            .and_then(|row| row["status"].as_str().map(str::to_owned))
    };
    assert_eq!(
        status().as_deref(),
        Some("started"),
        "given to the running turn"
    );
    wait_for("both answered", || {
        answers(&host, "after", "said-late-b") == 1 && answers(&host, "after", "said-ask-c") == 1
    });
    wait_for("the last turn to end", || host.state("after") == "done");
    assert_eq!(steers(&world).len(), 1, "{:?}", steers(&world));
    let own = prompted(&world);
    assert_eq!(own.iter().filter(|w| *w == "ask-c").count(), 1, "{own:?}");
    assert_eq!(own.iter().filter(|w| *w == "late-b").count(), 1, "{own:?}");
    let rows = host.turns("after");
    // Never read into the turn as a steer: it waited, and the next turn took it at its start
    // (with the words that turn never read, which waited too).
    let row = rows.iter().find(|row| row["id"] == "u-c").unwrap();
    assert_ne!(row["read_into"]["at"], "steer", "{row}");
    assert_eq!(answers(&host, "after", "said-ask-c"), 1);
}

/// The conversation's words, in order, of the rows that end in one of `ends`.
fn said_of(host: &Host, session: &str, ends: &[&str]) -> Vec<String> {
    host.conversation(session)
        .into_iter()
        .map(|(_, text)| text)
        .filter(|text| ends.iter().any(|end| text.ends_with(end)))
        .collect()
}

/// How a message's row says it was read into a turn (`read_into.at`), if it was.
fn read_at(host: &Host, session: &str, row: &str) -> Value {
    host.turns(session)
        .into_iter()
        .find(|turn| turn["id"] == row)
        .map_or(Value::Null, |turn| turn["read_into"]["at"].clone())
}

/// Issue 862. Two steers stored while a tool runs are read by OpenCode together, and answered
/// once: the answer names the last of them. Both are read into the turn, as steers, and neither
/// is deleted or run again.
#[test]
fn steers_opencode_reads_together_are_all_read_and_answered_once() {
    let world = world("opencode-lane-together", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "both", "opencode");
    asked(&host, "both", "ask-first");
    lane_ready(&socket);

    host.send("both", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    assert_eq!(host.send("both", "ask-p", "p")["queued"], true);
    wait_for("the first steer", || steers(&world).len() == 1);
    assert_eq!(host.send("both", "ask-q", "q")["queued"], true);
    wait_for("the second steer", || steers(&world).len() == 2);
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("one answer to both", || {
        answers(&host, "both", "said-ask-p+ask-q") == 1
    });
    wait_for("the turn to end", || host.state("both") == "done");
    assert_eq!(read_at(&host, "both", "u-p"), "steer");
    assert_eq!(read_at(&host, "both", "u-q"), "steer");
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    assert_eq!(
        said_of(&host, "both", &["-a", "-p", "-q"]),
        [
            "hold-a",
            "said-hold-a",
            "ask-p",
            "ask-q",
            "said-ask-p+ask-q"
        ]
    );
    asked(&host, "both", "ask-after");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "ask-after"]);
    assert_eq!(answers(&host, "both", "said-ask-p+ask-q"), 1);
}

/// Issue 862. Two steers that reached OpenCode as its run ended, which a run of their own
/// answered together before the lane read that run's stale idle: the session's answer names the
/// later one only. The lane counts both as answered and keeps the turn open; both are read into
/// it, answered once, and nothing is deleted.
#[test]
fn at_a_stale_idle_words_answered_with_later_ones_count_as_answered() {
    let world = world("opencode-lane-done-steer", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "done", "opencode");
    asked(&host, "done", "ask-first");
    lane_ready(&socket);

    host.send("done", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    host.send("done", "done-b", "b");
    wait_for("the first steer", || steers(&world).len() == 1);
    host.send("done", "done-c", "c");
    wait_for("the second steer", || steers(&world).len() == 2);
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the answer to both", || {
        answers(&host, "done", "said-done-b+done-c") == 1
    });
    wait_for("the turn to end", || host.state("done") == "done");
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    assert_eq!(read_at(&host, "done", "u-b"), "steer");
    assert_eq!(read_at(&host, "done", "u-c"), "steer");
    asked(&host, "done", "ask-after");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "ask-after"]);
    assert_eq!(answers(&host, "done", "said-done-b+done-c"), 1);
}

/// Issue 862. A steer posted after the message the last answer answered was not taken in by it:
/// it stays unread, is deleted at the idle, and runs once as a turn of its own.
#[test]
fn a_steer_after_the_last_answers_parent_runs_once_as_its_own_turn() {
    let world = world("opencode-lane-after-parent", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "after", "opencode");
    asked(&host, "after", "ask-first");
    lane_ready(&socket);

    host.send("after", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    host.send("after", "hold-p", "p");
    wait_for("the steer", || steers(&world).len() == 1);
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    // The steer is read and its answer holds; a message after it is posted then.
    wait_for("the steer's answer", || {
        world.place.root.join("holding-p").exists()
    });
    wait_for("the steer read", || {
        read_at(&host, "after", "u-p") == "steer"
    });
    host.send("after", "late-r", "r");
    wait_for("the second steer", || steers(&world).len() == 2);
    let late = steers(&world)[1][1].clone();
    std::fs::write(world.place.root.join("release-p"), "").unwrap();
    wait_for("the late words answered on their own", || {
        answers(&host, "after", "said-late-r") == 1
    });
    wait_for("the last turn to end", || host.state("after") == "done");
    assert_eq!(world.lines("deleted"), [late.as_str()]);
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "late-r"]);
    assert_ne!(read_at(&host, "after", "u-r"), "steer");
    assert_eq!(answers(&host, "after", "said-hold-p"), 1);
    assert_eq!(answers(&host, "after", "said-late-r"), 1);
}

/// Issue 864, the skew case. An older answer's parent is a message stored before the steer, not
/// one of this turn's steers, and a clock step makes the steer sort before it: message order
/// says the steer was taken in, but no run follows. The lane holds the turn open for a recheck
/// only. There no answer's parent is the steer or a later steer of this turn's own, so it is not
/// read: the turn ends as the idle would have, and the steer is deleted and run once as a turn of
/// its own, never marked read and never lost. Nothing hangs.
#[test]
fn a_turn_held_open_by_message_order_alone_ends_at_the_recheck() {
    let world = world("opencode-lane-skew", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "skew", "opencode");
    asked(&host, "skew", "ask-first");
    lane_ready(&socket);

    host.send("skew", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    host.send("skew", "skew-b", "b");
    wait_for("the steer", || steers(&world).len() == 1);
    let skewed = steers(&world)[0][1].clone();
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the held turn's answer", || {
        answers(&host, "skew", "said-hold-a") == 1
    });
    // Held open for the recheck: the words are not taken back at the idle.
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    let began = Instant::now();
    wait_for("the words taken back at the recheck", || {
        world.lines("deleted") == [skewed.as_str()]
    });
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    wait_for("the words answered on their own", || {
        answers(&host, "skew", "said-skew-b") == 1
    });
    wait_for("the last turn to end", || host.state("skew") == "done");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "skew-b"]);
    assert_ne!(read_at(&host, "skew", "u-b"), "steer");
    assert_eq!(answers(&host, "skew", "said-skew-b"), 1);
}

/// The lanes live now, as the apps read them: `(lanes, busy)` of OpenCode's.
fn live(host: &Host) -> (u64, u64) {
    let tool = &host.get("/lane-settings")["live"]["tools"]["opencode"];
    (
        tool["lanes"].as_u64().unwrap_or(0),
        tool["busy"].as_u64().unwrap_or(0),
    )
}

/// Issue 864's warm lane. OpenCode writes its own files into its configuration folder during the
/// first turn (its default configuration, its plugins' package file), after the lane beside that
/// turn was started. They are no part of how a server is started: the second turn runs on the
/// warm lane, which is busy with it, and nothing starts cold.
#[test]
fn the_second_turn_runs_on_the_lane_warmed_beside_the_first() {
    let world = world("opencode-lane-warm", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "warm", "opencode");
    asked(&host, "warm", "ask-first");
    assert!(
        world
            .place
            .root
            .join("config/opencode/package.json")
            .exists(),
        "OpenCode's own files were written during the first turn"
    );
    lane_ready(&socket);
    let lane_pid = lane_state(&socket).unwrap()["pid"].to_string();
    assert_eq!(live(&host), (1, 0));
    let cold_before = cold(&host);

    host.send("warm", "hold-second", "second");
    wait_for("the second turn", || {
        world.place.root.join("holding-second").exists()
    });
    assert_eq!(live(&host), (1, 1), "the warm lane runs the second turn");
    std::fs::write(world.place.root.join("release-second"), "").unwrap();
    wait_for("its answer", || {
        answers(&host, "warm", "said-hold-second") == 1
    });
    wait_for("the turn to end", || host.state("warm") == "done");
    assert_eq!(world.servers().last().unwrap(), &lane_pid);
    assert_eq!(cold(&host), cold_before, "nothing started cold");
    assert_eq!(
        world.lines("starts").len(),
        2,
        "the first turn's server and the lane's"
    );
}

/// Issue 864. The event of the answer that took two steered words in is lost, so the lane never
/// writes their reading as it happens, and the ids around them are skewed (a message stored
/// before them sorts after them). At the idle, message order holds the turn open; at the recheck
/// the session's stored list holds the answer, whose parent is the later of the two: both are
/// read into the turn then, the first proven by the later steer of the turn's own, whatever the
/// ids say. Nothing is deleted, and they are answered exactly once.
#[test]
fn words_whose_answer_was_never_told_are_read_by_the_stored_list_at_the_recheck() {
    let world = world("opencode-lane-lost-answer", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "lost", "opencode");
    asked(&host, "lost", "ask-first");
    lane_ready(&socket);

    host.send("lost", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    host.send("lost", "lost-b", "b");
    wait_for("the first steer", || steers(&world).len() == 1);
    host.send("lost", "lost-c", "c");
    wait_for("the second steer", || steers(&world).len() == 2);
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the answer to the words", || {
        answers(&host, "lost", "said-lost-b+lost-c") == 1
    });
    // The answer names the later steer: both were taken in, the first proven by the second.
    wait_for("the words read into the turn at the recheck", || {
        read_at(&host, "lost", "u-b") == "steer" && read_at(&host, "lost", "u-c") == "steer"
    });
    wait_for("the turn to end", || host.state("lost") == "done");
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    asked(&host, "lost", "ask-after");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "ask-after"]);
    assert_eq!(answers(&host, "lost", "said-lost-b+lost-c"), 1);
    assert_eq!(
        world
            .lines("answered")
            .iter()
            .filter(|w| *w == "lost-b+lost-c")
            .count(),
        1
    );
}

/// Issue 864. The lane's loop falls more than five seconds behind (here a permission it answers
/// takes 6.5 s) right after an idle that message order alone held open, with the new run's busy
/// event already waiting. The recheck fires only once nothing waits: the busy event is taken
/// first and cancels it, so the words are read into the turn and answered once, and nothing is
/// deleted.
#[test]
fn a_late_loop_takes_the_waiting_busy_event_before_its_recheck() {
    let world = world("opencode-lane-slow-loop", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "slow", "opencode");
    asked(&host, "slow", "ask-first");
    lane_ready(&socket);

    host.send("slow", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    host.send("slow", "slow-b", "b");
    wait_for("the steer", || steers(&world).len() == 1);
    let began = Instant::now();
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the answer to the words", || {
        answers(&host, "slow", "said-slow-b") == 1
    });
    wait_for("the turn to end", || host.state("slow") == "done");
    assert!(
        began.elapsed() > Duration::from_secs(6),
        "{:?}",
        began.elapsed()
    );
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    assert_eq!(read_at(&host, "slow", "u-b"), "steer");
    asked(&host, "slow", "ask-after");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "ask-after"]);
    assert_eq!(answers(&host, "slow", "said-slow-b"), 1);
}

/// Issue 864. The recheck's read of the session's messages fails: the turn stays open for one more
/// recheck, whose read succeeds and decides. The words' answer is there (its events were lost),
/// with the steer as its parent: they are read into the turn, nothing is deleted, and they are
/// answered once.
#[test]
fn a_failed_read_at_the_recheck_is_tried_once_more_and_that_read_decides() {
    let world = world("opencode-lane-flaky-read", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "flaky", "opencode");
    asked(&host, "flaky", "ask-first");
    lane_ready(&socket);

    host.send("flaky", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    host.send("flaky", "flaky-b", "b");
    wait_for("the steer", || steers(&world).len() == 1);
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the words read into the turn at the second recheck", || {
        read_at(&host, "flaky", "u-b") == "steer"
    });
    wait_for("the turn to end", || host.state("flaky") == "done");
    assert_eq!(world.lines("reads"), ["read", "failed", "read"]);
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    asked(&host, "flaky", "ask-after");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "ask-after"]);
    assert_eq!(answers(&host, "flaky", "said-flaky-b"), 1);
}

/// Issue 864. Both rechecks' reads of the session's messages fail: after the second the turn
/// ends as its idle would have, once, without the list. The words, which no run took in, are
/// deleted and run once as a turn of their own.
#[test]
fn two_failed_reads_end_the_turn_once_without_the_list() {
    let world = world("opencode-lane-broken-read", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "broken", "opencode");
    asked(&host, "broken", "ask-first");
    lane_ready(&socket);

    host.send("broken", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    host.send("broken", "broken-b", "b");
    wait_for("the steer", || steers(&world).len() == 1);
    let steered = steers(&world)[0][1].clone();
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the words taken back", || {
        world.lines("deleted") == [steered.as_str()]
    });
    assert_eq!(world.lines("reads"), ["read", "failed", "failed"]);
    wait_for("the words answered on their own", || {
        answers(&host, "broken", "said-broken-b") == 1
    });
    wait_for("the last turn to end", || host.state("broken") == "done");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "broken-b"]);
    assert_ne!(read_at(&host, "broken", "u-b"), "steer");
    assert_eq!(answers(&host, "broken", "said-hold-a"), 1);
    assert_eq!(answers(&host, "broken", "said-broken-b"), 1);
}

/// Whether any row of the conversation holds OpenCode's summary for itself.
fn summary_filed(host: &Host, session: &str) -> bool {
    host.conversation(session)
        .iter()
        .any(|(_, text)| text.contains("Summarize conversation history"))
}

/// Issue 874. OpenCode compacts its context by itself before it answers, on a turn's own
/// server and on the lane alike: its summary for itself is no reply and no row of the
/// conversation; the answer after it is the turn's one reply.
#[test]
fn opencodes_own_compaction_files_only_the_answer_after_it() {
    let world = world("opencode-compaction", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    for x in ["a", "b"] {
        std::fs::write(world.place.root.join(format!("release-{x}")), "").unwrap();
        std::fs::write(world.place.root.join(format!("summarized-{x}")), "").unwrap();
    }
    let host = world.host();
    let socket = world.agent(&host, "kai", "opencode");
    // The first turn, on its own server.
    asked(&host, "kai", "compact-a");
    lane_ready(&socket);
    let lane_pid = lane_state(&socket).unwrap()["pid"].to_string();
    // A turn on the lane.
    asked(&host, "kai", "compact-b");
    assert_eq!(world.servers().last().unwrap(), &lane_pid);
    assert_eq!(world.lines("compacted"), ["compact-a", "compact-b"]);
    assert!(
        !summary_filed(&host, "kai"),
        "{:?}",
        host.conversation("kai")
    );
    let said: Vec<(String, String)> = host.conversation("kai");
    assert_eq!(
        said,
        [
            ("user".to_owned(), "compact-a".to_owned()),
            ("assistant".to_owned(), "said-compact-a".to_owned()),
            ("user".to_owned(), "compact-b".to_owned()),
            ("assistant".to_owned(), "said-compact-b".to_owned()),
        ]
    );
}

/// Issue 874. A message steered into a lane turn before OpenCode compacts its context is not
/// read by the compaction's summary, though that summary answers a message stored after it: it
/// is read when the answer after the compaction starts, answered there once, and nothing is
/// deleted.
#[test]
fn a_steer_before_a_compaction_is_read_by_the_answer_after_it_not_by_the_summary() {
    let world = world("opencode-compaction-steer", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "kai", "opencode");
    asked(&host, "kai", "ask-first");
    lane_ready(&socket);

    host.send("kai", "compact-d", "d");
    wait_for("the turn's work", || {
        world.place.root.join("holding-d").exists()
    });
    assert_eq!(host.send("kai", "ask-s", "s")["queued"], true);
    wait_for("the steer", || steers(&world).len() == 1);
    std::fs::write(world.place.root.join("release-d"), "").unwrap();
    wait_for("the compaction's summary", || {
        world.place.root.join("summarizing-d").exists()
    });
    // The summary's start has reached the lane: it read nothing.
    std::thread::sleep(Duration::from_millis(500));
    assert_ne!(read_at(&host, "kai", "u-s"), "steer");
    std::fs::write(world.place.root.join("summarized-d"), "").unwrap();
    wait_for("the answer after the compaction", || {
        answers(&host, "kai", "said-compact-d+ask-s") == 1
    });
    wait_for("the turn to end", || host.state("kai") == "done");
    assert_eq!(read_at(&host, "kai", "u-s"), "steer");
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    assert!(!summary_filed(&host, "kai"));
    asked(&host, "kai", "ask-after");
    assert_eq!(prompted(&world), ["ask-first", "compact-d", "ask-after"]);
    assert_eq!(answers(&host, "kai", "said-compact-d+ask-s"), 1);
}

/// Issue 874. A Stop while OpenCode writes its compaction's summary: the steer stored before it
/// was answered by no one, so it is not read, is taken back, and runs once as a turn of its own.
#[test]
fn a_steer_before_a_compaction_a_stop_cut_short_runs_once_on_its_own() {
    let world = world("opencode-compaction-stop", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "kai", "opencode");
    asked(&host, "kai", "ask-first");
    lane_ready(&socket);

    host.send("kai", "compact-e", "e");
    wait_for("the turn's work", || {
        world.place.root.join("holding-e").exists()
    });
    host.send("kai", "ask-t", "t");
    wait_for("the steer", || steers(&world).len() == 1);
    let steered = steers(&world)[0][1].clone();
    std::fs::write(world.place.root.join("release-e"), "").unwrap();
    wait_for("the compaction's summary", || {
        world.place.root.join("summarizing-e").exists()
    });
    std::thread::sleep(Duration::from_millis(500));
    host.post("/stop", json!({"session": "kai"}));
    wait_for("the steer taken back", || {
        world.lines("deleted") == [steered.as_str()]
    });
    assert_ne!(read_at(&host, "kai", "u-t"), "steer");
    // A Stop holds what waits until the user's next message; then the steer runs once.
    asked(&host, "kai", "ask-after");
    wait_for("the steer answered on its own", || {
        answers(&host, "kai", "said-ask-t") == 1
    });
    wait_for("the last turn to end", || host.state("kai") == "done");
    assert!(!summary_filed(&host, "kai"));
    let own = prompted(&world);
    assert_eq!(own.iter().filter(|w| *w == "ask-t").count(), 1, "{own:?}");
    assert_eq!(answers(&host, "kai", "said-ask-t"), 1);
}

/// Issue 878. A steer that reaches OpenCode as its run ends starts a run of its own, which
/// compacts the context and then answers OpenCode's own message to go on; none of that run's
/// events reaches the lane. Message order holds the turn open for the recheck, and there the
/// answer after the compaction proves the steer read, though its parent is OpenCode's message,
/// not the steer: it is read once, nothing is deleted, and it is never run again.
#[test]
fn a_recheck_reads_a_steer_the_answer_after_a_compaction_took_in() {
    let world = world("opencode-recheck-compaction", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "wrap", "opencode");
    asked(&host, "wrap", "ask-first");
    lane_ready(&socket);

    host.send("wrap", "hold-a", "a");
    wait_for("the held turn", || {
        world.place.root.join("holding-a").exists()
    });
    host.send("wrap", "wrap-b", "b");
    wait_for("the steer", || steers(&world).len() == 1);
    std::fs::write(world.place.root.join("release-a"), "").unwrap();
    wait_for("the steer read at the recheck", || {
        read_at(&host, "wrap", "u-b") == "steer"
    });
    wait_for("the turn to end", || host.state("wrap") == "done");
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    asked(&host, "wrap", "ask-after");
    assert_eq!(prompted(&world), ["ask-first", "hold-a", "ask-after"]);
    assert_eq!(
        world
            .lines("answered")
            .iter()
            .filter(|w| *w == "wrap-b")
            .count(),
        1
    );
}

/// Issue 878. A steer posted while OpenCode writes its compaction's summary, whose answer after
/// the compaction (to OpenCode's own message to go on) was never told to the lane: the lane saw
/// the steer stored before that message, so the recheck reads it. Nothing is deleted, and it is
/// never run again.
#[test]
fn a_steer_stored_during_the_summary_is_read_through_the_compaction() {
    let world = world("opencode-878-during", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    std::fs::write(world.place.root.join("release-d"), "").unwrap();
    let host = world.host();
    let socket = world.agent(&host, "kai", "opencode");
    asked(&host, "kai", "ask-first");
    lane_ready(&socket);

    host.send("kai", "compactq-d", "d");
    wait_for("the summary", || {
        world.place.root.join("summarizing-d").exists()
    });
    host.send("kai", "ask-s", "s");
    wait_for("the steer", || steers(&world).len() == 1);
    std::fs::write(world.place.root.join("summarized-d"), "").unwrap();
    wait_for("the steer read at the recheck", || {
        read_at(&host, "kai", "u-s") == "steer"
    });
    wait_for("the turn to end", || host.state("kai") == "done");
    assert!(
        world.lines("deleting").is_empty(),
        "{:?}",
        world.lines("deleting")
    );
    asked(&host, "kai", "ask-after");
    assert_eq!(prompted(&world), ["ask-first", "compactq-d", "ask-after"]);
    assert_eq!(
        world
            .lines("answered")
            .iter()
            .filter(|w| *w == "compactq-d+ask-s")
            .count(),
        1
    );
}

/// Issue 878. A steer posted after OpenCode's message to go on was seen, which its answer did not
/// take in: it is not read through the compaction, and runs once as a turn of its own.
#[test]
fn a_steer_posted_after_the_go_on_message_runs_once() {
    let world = world("opencode-878-after", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    for name in ["release-f", "summarized-f", "pause-f"] {
        std::fs::write(world.place.root.join(name), "").unwrap();
    }
    let host = world.host();
    let socket = world.agent(&host, "kai", "opencode");
    asked(&host, "kai", "ask-first");
    lane_ready(&socket);

    host.send("kai", "compactq-f", "f");
    wait_for("the message to go on", || {
        world.place.root.join("wenton-f").exists()
    });
    std::thread::sleep(Duration::from_millis(300));
    host.send("kai", "after-s", "s");
    wait_for("the steer", || steers(&world).len() == 1);
    let steered = steers(&world)[0][1].clone();
    std::fs::write(world.place.root.join("answer-f"), "").unwrap();
    wait_for("the steer taken back", || {
        world.lines("deleted") == [steered.as_str()]
    });
    wait_for("the steer answered on its own", || {
        answers(&host, "kai", "said-after-s") == 1
    });
    wait_for("the last turn to end", || host.state("kai") == "done");
    assert_ne!(read_at(&host, "kai", "u-s"), "steer");
    let own = prompted(&world);
    assert_eq!(own.iter().filter(|w| *w == "after-s").count(), 1, "{own:?}");
    assert_eq!(answers(&host, "kai", "said-after-s"), 1);
}

/// Issue 878, the edge. A steer whose post answered while OpenCode wrote its summary, but which
/// OpenCode stored only after its message to go on, and never answered: the lane saw it stored
/// after that message, so it is not read through the compaction; it runs once as a turn of its
/// own and is never lost.
#[test]
fn a_steer_stored_only_after_the_go_on_message_runs_once() {
    let world = world("opencode-878-tardy", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    std::fs::write(world.place.root.join("release-g"), "").unwrap();
    let host = world.host();
    let socket = world.agent(&host, "kai", "opencode");
    asked(&host, "kai", "ask-first");
    lane_ready(&socket);

    host.send("kai", "compactq-g", "g");
    wait_for("the summary", || {
        world.place.root.join("summarizing-g").exists()
    });
    host.send("kai", "tardy-s", "s");
    wait_for("the steer", || steers(&world).len() == 1);
    let steered = steers(&world)[0][1].clone();
    std::fs::write(world.place.root.join("summarized-g"), "").unwrap();
    wait_for("the steer taken back", || {
        world.lines("deleted") == [steered.as_str()]
    });
    wait_for("the steer answered on its own", || {
        answers(&host, "kai", "said-tardy-s") == 1
    });
    wait_for("the last turn to end", || host.state("kai") == "done");
    assert_ne!(read_at(&host, "kai", "u-s"), "steer");
    let own = prompted(&world);
    assert_eq!(own.iter().filter(|w| *w == "tardy-s").count(), 1, "{own:?}");
}

/// Issue 915, reproduction (diagnosis only, not for landing). A cold agent's first turn runs on
/// its own server while its lane starts beside it; four messages sent meanwhile wait, and run
/// together as the next turn, on the lane. That turn must end, the queue must empty, and a message
/// sent after it must be answered once, as its own turn.
#[test]
fn issue_915_the_queued_messages_turn_on_a_cold_lane_ends() {
    let world = world("opencode-915", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let host = world.host();
    let socket = world.agent(&host, "w2", "opencode");

    host.send("w2", "hold-long", "long");
    wait_for("the first turn", || {
        world.place.root.join("holding-long").exists()
    });
    for (n, word) in ["ask-alpha", "ask-bravo", "ask-charlie", "ask-delta"]
        .iter()
        .enumerate()
    {
        let sent = host.send("w2", word, &format!("q{n}"));
        assert_eq!(sent["queued"], true, "{sent}");
        std::thread::sleep(Duration::from_millis(300));
    }
    lane_ready(&socket);
    std::fs::write(world.place.root.join("release-long"), "").unwrap();
    wait_for("the queued messages answered", || {
        [
            "said-ask-alpha",
            "said-ask-bravo",
            "said-ask-charlie",
            "said-ask-delta",
        ]
        .iter()
        .all(|said| answers(&host, "w2", said) == 1)
    });
    let began = Instant::now();
    wait_within(
        "the queued-messages turn to end",
        Duration::from_secs(30),
        || host.state("w2") == "done",
    );
    eprintln!(
        "915: ended {:?} after its answers; servers {:?}",
        began.elapsed(),
        world.servers()
    );
    let queue = host.get("/turn-queue?session=w2");
    assert!(queue["items"].as_array().unwrap().is_empty(), "{queue}");
    asked(&host, "w2", "ask-after");
    assert_eq!(answers(&host, "w2", "said-ask-after"), 1);
}

/// Issue 923. On a cold lane the turn's own server can find OpenCode's database locked by the
/// lane's, starting beside it, and end before it says where it listens. It is started again, not
/// left to `opencode run`, which tells none of OpenCode's retries: a provider that refuses the
/// account (a free tier's limit) ends the turn at once, as a failed turn of a usage limit, on the
/// first turn as on a lane turn, and the turn after runs.
#[test]
fn a_provider_out_of_free_usage_ends_the_turn_as_a_usage_limit_on_a_cold_lane_too() {
    let world = world("opencode-refused", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    std::fs::write(world.place.root.join("locked-turn-once"), "").unwrap();
    let host = world.host();
    let socket = world.agent(&host, "refused", "opencode");
    let failed = |id: &str| {
        let rows = host.turns("refused");
        let at = rows
            .iter()
            .position(|row| row["id"] == format!("u-{id}"))
            .unwrap_or_else(|| panic!("no row of {id}: {rows:?}"));
        rows[at..]
            .iter()
            .find(|row| row["turn"].is_object())
            .cloned()
    };

    for (word, on) in [
        ("refused-cold", "its own server"),
        ("refused-lane", "the lane"),
    ] {
        host.send("refused", word, word);
        wait_within(
            &format!("the refused turn on {on} to end"),
            Duration::from_secs(20),
            || failed(word).is_some(),
        );
        let end = failed(word).unwrap();
        assert_eq!(end["turn"]["status"], "failed", "{end}");
        assert_eq!(end["turn"]["kind"], "usage_limit", "{end}");
        let said = host.turns("refused");
        let why = said
            .iter()
            .find(|row| row["id"] == format!("marker-u-{word}"))
            .unwrap_or_else(|| panic!("no failure row: {said:?}"));
        assert_eq!(why["failure_kind"], "usage_limit", "{why}");
        assert!(
            why.to_string().contains("Free usage exceeded"),
            "the provider's words: {why}"
        );
        if word == "refused-cold" {
            assert!(
                !world.place.root.join("locked-turn-once").exists(),
                "the turn's first server never found the database locked"
            );
            lane_ready(&socket);
        }
    }
    assert_eq!(world.lines("refused"), ["refused-cold", "refused-lane"]);
    asked(&host, "refused", "ask-after");
}

/// Issue 908. Two OpenCode servers that open its database at the same moment (the lane's, started
/// beside the agent's first turn, and that turn's own) can find it locked, and one ends before it
/// says where it listens. The lane's is started once more, and the turns after run on the lane.
#[test]
fn a_lane_whose_server_ends_before_it_listens_is_started_once_more() {
    let world = world("opencode-start-again", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    std::fs::write(world.place.root.join("locked-once"), "").unwrap();
    let host = world.host();
    let socket = world.agent(&host, "again", "opencode");
    asked(&host, "again", "ask-one");
    lane_ready(&socket);
    assert!(
        !world.place.root.join("locked-once").exists(),
        "the lane's first server ended before it listened"
    );
    let lane_pid = lane_state(&socket).unwrap()["pid"].to_string();
    asked(&host, "again", "ask-two");
    assert_eq!(
        world.servers().last().unwrap(),
        &lane_pid,
        "the turn after ran on the lane"
    );
}

/// Issue 921. A session made in another folder than the agent's (an `opencode run` that took the
/// Host's folder made such sessions, issue 915) runs, and tells its events, only in that folder.
/// The turn on the agent's own server and the lane's turns follow it there, so every turn ends
/// and is answered instead of thinking for ever.
#[test]
fn a_session_made_in_another_folder_is_followed_there_and_its_turns_end() {
    let world = world("opencode-session-folder", "");
    let _lanes = Lanes(world.place.root.clone());
    std::fs::create_dir_all(world.place.root.join("work")).unwrap();
    let elsewhere = world.place.root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(
        world.place.root.join("session-folder"),
        elsewhere.to_string_lossy().as_bytes(),
    )
    .unwrap();
    let host = world.host();
    let socket = world.agent(&host, "moved", "opencode");
    asked(&host, "moved", "ask-one");
    lane_ready(&socket);
    asked(&host, "moved", "ask-two");
    asked(&host, "moved", "ask-three");
    let lane_pid = lane_state(&socket).unwrap()["pid"].to_string();
    let servers = world.servers();
    assert_eq!(servers[1..], [lane_pid.clone(), lane_pid], "{servers:?}");
    assert_eq!(answers(&host, "moved", "said-ask-three"), 1);
}
