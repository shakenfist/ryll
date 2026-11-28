# Phase 2: Inventory

Master plan: [PLAN-untrusted-value-sweep.md](PLAN-untrusted-value-sweep.md).

## Planning effort

**High.** The phase decides what the rest of the plan is for.
Phase 1 found three problems in one afternoon's review; this phase
answers whether that means three or thirty, and the answer sets the
size of phases 3, 4 and 5. Getting it wrong in the cautious
direction manufactures a dozen pointless refusal paths; getting it
wrong in the other direction closes the plan over an open hole.

**Review effort: medium.** Every row of the inventory carries a
`file:line`, so a reviewer can check any claim by reading one site
rather than re-deriving the sweep. What needs real attention is not
the rows but the three judgement calls: the verdict vocabulary
(decision 2), the invisible-character answer (decision 3), and
which rows are held back from the public plan (decision 6).

## Scope

In:

* An inventory, in this file, of every server-chosen wire value
  that escapes into renderer state, and every server-supplied
  string, with a verdict each: `bounded`, `narrow` or `open`.
* Coverage, channel by channel, of `main` (including the
  `vd_agent` messages tunnelled through `AGENT_DATA`), `display`,
  `cursor`, `inputs`, the rest of `playback`, `usbredir`,
  `webdav`, the `port`/`spicevmc` message verbs those two carry,
  the arms every channel shares (`PING`, `SET_ACK`, `NOTIFY`,
  `DISCONNECTING`), and the link handshake.
* The two things phase 1 noticed and did not chase:
  `PlaybackStart::format`, and the log-volume and
  notification-store consequences of a 64 KiB `NOTIFY`.
* An answer to the master plan's invisible-character question
  (decision 3).
* A worklist for phase 3: the `open` rows, in the order they
  should be closed, each with the refusal site and the counter
  name it will need.
* Corrections to the master plan's phase 2 section where this
  survey found it wrong, and to its `docs/plans/index.md` row.

Out:

* **Any code change at all.** Not one bound, not one
  `warn_once!`, not one test -- even where the fix is a single
  line and obvious. Every fix is phase 3. The only files this
  phase writes are this plan, the master plan and
  `docs/plans/index.md`. This is the constraint most likely to be
  broken by a sub-agent that finds something alarming, and the
  briefs say so.
* The gateway question. Where ryll re-emits a value to a third
  party, the inventory records that the value is re-emitted and
  stops; validating it is phase 4, which settles open question 3
  first.
* The regression guard. Phase 5 owns open questions 1 and 2; the
  inventory's job is to leave it a list of what the guard has to
  catch, not to design the guard.
* Content a human asked for: audio amplitude, pixel brightness,
  clipboard text the user copied. The master plan's *What is
  deliberately not in scope* governs, and open question 4 stays
  unanswered.
* The 64 KiB `NOTIFY` as a volume problem. Recorded as a row,
  with a pointer to issue #436; see decision 5.
* Record, tunnel and smartcard channels. `session.rs:1310-1313`
  refuses to link all three, so they handle no server messages
  and have no state to escape into.

## What the survey found

The master plan's phase 2 section is accurate on every factual
claim this survey could check, which is worth saying plainly: six
specific assertions were tested against the tree and six hold.
Two things about it are stale or imprecise, and both are already
corrected in the master plan by the commit that added this file --
no step needs to redo them. Measured on `develop` at `cc7c7f6`.

**The six claims that hold.**

1. *"`display` stream create and clip geometry, already largely
   bounded -- confirm rather than assume."* Bounded, and by named
   constants: `MAX_SURFACE_PIXELS` and `MAX_SURFACE_DIMENSION`
   (`shakenfist-spice-renderer/src/display/`), `MAX_SURFACE_ID`
   and `MAX_TOTAL_SURFACE_PIXELS`
   (`shakenfist-spice-renderer/src/surface_mirror.rs:33,42`), and
   `MAX_CLIP_RECTS` (`display/clip.rs:41`). The phase still has to
   confirm each is applied before the allocation it sizes rather
   than merely defined, which is a different question.
2. *"`PlaybackStart::format` is ignored entirely (the data path
   assumes S16)."* Holds, with one nuance: it is read once, at
   `channels/playback.rs:1211`, and used only in the `info!` on
   the next line. The decoder is chosen from `audio_mode`, which
   comes from the separate `MODE` message, and a RAW stream is
   converted by `pcm_bytes_to_i16`
   (`channels/playback.rs:308-314`), which is S16-LE and drops a
   trailing odd byte.
3. *"A 64 KiB `NOTIFY` per message is a log-volume lever even once
   sanitised."* Holds, and is two levers rather than one. The cap
   is `NOTIFY_MAX_MESSAGE_LEN`
   (`shakenfist-spice-protocol/src/messages/common.rs:200`), and
   `main_channel.rs:1227-1250` both `warn!`s the text per message
   and pushes a `NotificationEntry` per message. The second half
   is the one phase 1 did not name: the sanitised text goes into a
   store, not only a log line.
4. *"Phase 1's review swept every `from_utf8_lossy` outside test
   code."* Holds. Eight call sites remain across the four crates.
   Two are sanitised (`proxy.rs:481-482`,
   `channels/usbredir.rs:1126`), one is the sanitising accessor
   itself (`messages/common.rs:256`), four are inside
   `#[cfg(test)] mod tests` in `webdav/server.rs` (the module
   opens at line 71), and one is the guest clipboard at
   `main_channel.rs:2105`, which open question 4 holds
   deliberately.
5. *"`sanitise_untrusted` deliberately passes invisible characters
   ... (zero-width characters, the U+E0000 tag block, the U+FFF9
   to U+FFFB annotation marks)."* Holds: `is_refused`
   (`shakenfist-spice-protocol/src/text.rs:64-85`) refuses C0 and
   `DEL`, C1, `U+2028`/`U+2029`, and the `Bidi_Control` set, and
   nothing else. Decision 3 answers it.
6. *"Two more reached a log or an error unsanitised and were closed
   in Phase 1 itself."* Holds, both of them, at the two sites in
   claim 4.

**Correction 1: ryll has no `port` or `spicevmc` channel, so
"the generic `port`/`spicevmc` paths" is a list of two message
verbs, not a channel to sweep.** `ChannelType::Port` exists in the
enum (`shakenfist-spice-protocol/src/constants.rs:13-25`) but
`session.rs:1310-1313` links it as `Skip("not supported")`,
alongside `Record`, `Tunnel` and `Smartcard`. SPICEVMC is a
transport verb: `spicevmc_server::DATA` and `COMPRESSED_DATA` are
dispatched inside `channels/usbredir.rs` and
`channels/webdav.rs`, and `port_server::INIT | EVENT` is one arm
of `channels/webdav.rs:389-394` that deliberately does nothing.
So that part of the inventory is covered by step 2d's two channels
and needs no separate sweep.

**Correction 2: the sanitiser's refused set is wider than the
phase 1 row describes.** Step 1b's brief says "C0, C1, `DEL` and
bidi formatting characters"; review round 1 of #815 added `U+061C`
(ARABIC LETTER MARK) and the two mandatory line separators
`U+2028`/`U+2029` in commit `b9dcd61`, *Refuse U+061C and the
line separators too.*. `docs/spice-protocol.md:916-921` and
`STYLEGUIDE.md:357` are already right; only the plan's own step
row was behind, and it now says so.

**Sizing, which is why the step split is what it is.** The
renderer dispatches server messages in 79 arms across seven channels
in roughly 19,500 lines of `channels/` code -- `display` 29 arms
in 6,347 lines, `main` 13 in 3,929 (plus about 20 `vd_agent`
sub-messages inside `AGENT_DATA`), `cursor` 11, `playback` 10,
`inputs` 6, `usbredir` 5, `webdav` 5. Three of those arms match
two message verbs each (`INVAL_PALETTE | INVAL_ALL_PALETTES` and
`STREAM_DATA | STREAM_DATA_SIZED` in display, `port_server::INIT
| EVENT` in webdav), so 79 arms cover 82 message types. That is too much for one
sub-agent to hold at once and too interleaved to split by message
type, so the split is by channel, weighted so the two large
channels get a step each.

**Phase 1 is genuinely complete**, which this phase's first commit
records. It landed as pull request #815, merge commit `f452676`,
merged 2026-11-27. Four of its deliverables were spot-checked
against the tree and all four are present:
`PlaybackStart::playable` with its four constants
(`messages/playback.rs:47-74`),
`shakenfist-spice-protocol/src/text.rs` with `sanitise_untrusted`
and `is_refused`, the `starts_refused` counter in the channel,
the snapshot, the control socket and both docs pages
(`docs/channel-diagnostics-audit.md:212`,
`docs/troubleshooting.md:815`), and the two `STYLEGUIDE.md`
sections at lines 325 and 357 with the `AGENTS.md:142` pointer.
No branch or worktree survives it; the remote branch is deleted.

## Decisions

**1. The inventory table lives in this file, as the master plan
directs. Its durable conclusions go to `docs/spice-protocol.md`
in phase 3, not here.** A plan file is retired eventually and its
reasoning migrates into `docs/` then, so a table that must outlive
the plan is in the wrong place -- but relocating the deliverable
now would both contradict the master plan and front-run phase 3,
which is the phase that *changes* the verdicts. Writing a
`docs/` page in this phase would mean publishing a page that says
"open" about rows phase 3 closes a week later. So: the working
table is here, and phase 3's definition of done carries the
migration of the surviving bounds into
`docs/spice-protocol.md`'s "Values a server chooses" section,
which already has the right shape for it.

The repository enforces half of this decision mechanically, which
settles it. The `docs-line-references` pre-commit hook
(`.pre-commit-config.yaml`, hook id `docs-line-references`)
rejects any `file.rs` line reference in a markdown file and
excludes exactly one directory: `plans/`. A table whose every row
cites a line number therefore *cannot* live under `docs/` in the
form this phase writes it, and the migration in phase 3 is a
rewrite that drops the line numbers for named functions and
constants -- which is the right shape for a reference page anyway,
and the one `docs/spice-protocol.md` already uses.

**2. Three verdicts, defined, and every row carries a
`file:line`.** The master plan's vocabulary -- "already bounded,
bounded by narrowness, or open" -- becomes:

* **`bounded`** -- an explicit check refuses or caps the value
  before anything is sized, divided, indexed or allocated from
  it. The citation is the check, not the field.
* **`narrow`** -- no check exists and none is needed, because
  every value the type can hold is harmless at every use. The
  cell must say *what makes it harmless*, naming the uses. "It is
  only a `u8`" does not qualify if that `u8` indexes a `Vec`;
  "it is a `u8` and the only use is a `match` with a `_` arm"
  does.
* **`open`** -- nothing refuses it and something downstream sizes,
  divides, indexes, allocates or re-emits by it.

A row without a citation is an assertion, and the point of the
inventory is that the next reader can check any single row by
reading one site. There is deliberately no fourth verdict for
"probably fine": the discomfort of having to write `open` next to
something that is almost certainly harmless is the mechanism that
stops the sweep rationalising.

**3. Invisible characters stay passed. `sanitise_untrusted`'s
refused set is not widened in this plan.** This answers the
master plan's phase 2 question. The three harms the function
exists to stop are forging a record, driving a terminal, and
reordering what a human sees; hiding text does none of them, and
the raw bytes stay on `Notify::message` for a reader who needs to
know exactly what arrived -- including the bug report capture,
which records them verbatim. Against that, a filter wide enough
to catch hiding characters catches `U+200D` ZERO WIDTH JOINER and
`U+200C` ZERO WIDTH NON-JOINER, which are load-bearing in
Persian, Hindi and every multi-person emoji sequence. Mangling a
localised notify to defend against a server that can already lie
in plain text is the wrong trade, and not mangling localised text
is the property the current set was designed around.

Two candidates would cost no legitimate text and are recorded in
the inventory as `narrow` with this reasoning rather than
silently omitted: `U+FFF9`-`U+FFFB`, the interlinear annotation
marks, which Unicode deprecates for interchange, and `U+E0001`
LANGUAGE TAG, deprecated since Unicode 5.1. Neither appears in
any living script's text. They are not closed here because this
phase changes no code, and they go to the master plan's *Future
work* rather than phase 3's worklist: a plan should not spend a
commit on a character nobody can send on purpose. If a reviewer
wants them, they are a two-line change to `is_refused` and one
test.

**4. `PlaybackStart::format` is `narrow`, and the inventory says
why rather than leaving it unexplained.** Validating `format`
would validate a field ryll does not act on: the decoder comes
from `MODE`, and the RAW path is S16-LE by construction
(`pcm_bytes_to_i16` reads two bytes at a time and drops a
trailing odd byte, so no `format` value can make it read out of
bounds or allocate more than the payload). The real question the
field raises is a *behaviour* one -- if a server declares a
format that is not S16 and sends RAW data, ryll renders noise
rather than refusing -- and that is an audio-correctness bug, not
a boundary one. It goes to the master plan's *Future work*, with
the note that the honest fix is to refuse a `MODE`/`format`
combination ryll cannot play, which is a phase 3 candidate only if
the inventory finds it reachable.

**5. The 64 KiB `NOTIFY` is recorded as two rows and designed
in neither.** The log-volume half belongs to issue #436
(per-channel message size caps), which the master plan's *Future
work* already names: a rate limit is a different mechanism from
value validation, and this plan's mission is what a value
*means*. The notification-store half is different and stays in
scope -- an unbounded store fed one entry per message is state
that a server grows without limit, which is exactly rule 1 of
the mission statement. Step 2b resolves whether
`ryll/src/notifications.rs` already caps it; if it does not, that
is an `open` row for phase 3.

**6. An `open` row whose victim is a third party across the
RDP or WebRTC boundary is not written into this public plan.** It
is reported to the operator in the step's hand-back, named in this
file only as "one gateway row, held, reported", and lands with its
fix in phase 3 or 4 -- the shape phase 1 used, where #815 carried
the finding and the fix in one pull request. Every other `open`
row publishes in full, including the exploitation path.

The asymmetry is deliberate and is the decision most likely to be
argued with. The counter-argument is good: ryll is open source, so
the code *is* the disclosure, and a row saying "field X is
unchecked" tells an attacker who has read `channels/display.rs`
nothing new. For client-side rows that argument wins outright,
which is why they publish -- the victim is the operator of a ryll
that chose to connect to a hostile server, the blast radius is
their own process, and a published row is how the fix gets
reviewed. It stops winning at the gateway boundary, because there
the victim is a third party who never chose to trust the guest,
cannot see ryll's logs, and has no way to act on a disclosure. The
repository has the precedent in the other direction too: the RDP
frontend's phase 7 findings are held unpushed pending an upstream
reply. If no gateway row turns up, this decision costs nothing.

**7. The steps run sequentially, not in parallel.** Every
inventory step appends a section to this one file, so running two
at once buys nothing but a merge conflict. Step 2f depends on all
of 2a-2e.

**8. The inventory asks "how far from here" for every row, in its
own column.** The master plan's framing is that the question is
not "is it parsed safely" but "what does the value do after it is
stored, and how far from here does that happen". That is the
column that makes the table worth writing: the playback finding
was only serious because the channel count crossed a thread
boundary into a real-time callback, and a row that records
"sized a `Vec` three functions away on another thread" is
actionable where "unchecked `u32`" is not.

## Step plan

| Step | Effort | Model | Isolation | Brief for sub-agent |
|------|--------|-------|-----------|---------------------|
| 2a | high | opus | none | Inventory the `display` channel's server-chosen values. Read `shakenfist-spice-renderer/src/channels/display.rs` (6,347 lines, 29 server message arms), `shakenfist-spice-renderer/src/surface_mirror.rs`, and `shakenfist-spice-renderer/src/display/` including `clip.rs`. For every arm, list each wire field that is stored into channel state or used to size, divide, index or allocate, and give it a verdict per decision 2 with a `file:line`. The existing bounds to verify are *applied* and not merely defined: `MAX_SURFACE_PIXELS` and `MAX_SURFACE_DIMENSION`, `MAX_SURFACE_ID` and `MAX_TOTAL_SURFACE_PIXELS` (`surface_mirror.rs:33,42`), `MAX_CLIP_RECTS` (`display/clip.rs:41`), and `MAX_CONCURRENT_STREAMS` with its `streams_rejected_total` counter (`display.rs:1792-1808`) -- note that last one bounds the *count* of streams, not any stream's geometry, so stream and clip geometry is a separate question from it. Pay particular attention to `STREAM_CREATE`, `STREAM_CLIP`, `STREAM_DATA_SIZED`, `SURFACE_CREATE`, `MONITORS_CONFIG` and `INVALIDATE_LIST`, and to the stream id and surface id used as map keys. Fill the "how far from here" column per decision 8. Append one `### Display` section to the inventory in `docs/plans/PLAN-untrusted-value-sweep-phase-02-inventory.md`. **Change no code**, not even an obvious one-line bound -- phase 3 owns every fix. Read `STYLEGUIDE.md`'s "Server-chosen values" section first; it is the convention the verdicts are measured against |
| 2b | high | opus | none | Inventory the `main` channel and the `vd_agent` messages tunnelled through it. Read `shakenfist-spice-renderer/src/channels/main_channel.rs` (3,929 lines, 13 server arms), `shakenfist-spice-renderer/src/channels/agent_queue.rs`, `shakenfist-spice-protocol/src/messages/main.rs`, `vd_agent.rs` and `agent_stream.rs`. Cover `INIT` (the agent token count, the multimedia time, the display sizes), `CHANNELS_LIST`, `MOUSE_MODE`, `MULTI_MEDIA_TIME`, `AGENT_CONNECTED_TOKENS`, `AGENT_TOKEN`, `AGENT_DATA` and `DISCONNECTING`, then every `VD_AGENT_*` sub-message inside `AGENT_DATA`: `MONITORS_CONFIG` (monitor count and per-monitor geometry), `ANNOUNCE_CAPABILITIES`, `CLIPBOARD`, `CLIPBOARD_GRAB`, `CLIPBOARD_REQUEST`, `REPLY`, `ERROR`. Known bounds to verify are applied: `MAX_CLIPBOARD_DATA_SIZE` (100 MiB) and `MAX_AGENT_MESSAGE_SIZE` at `shakenfist-spice-protocol/src/messages/agent_stream.rs:46-53`, and `VD_AGENT_MAX_DATA_SIZE`. Two specific questions to resolve and record: (i) does the agent token accounting let a server-chosen token count drive an unbounded queue in `agent_queue.rs`; (ii) is the notification store in `ryll/src/notifications.rs` capped, given `main_channel.rs:1227-1250` pushes one `NotificationEntry` per `NOTIFY` with no limit visible at the push site -- decision 5 says the store is in scope even though the log volume is not. The guest clipboard at `main_channel.rs:2105` is held by the master plan's open question 4: record it as a row with that pointer and do not design anything. Append one `### Main and vd_agent` section. **Change no code** |
| 2c | medium | opus | none | Inventory `cursor`, `inputs` and the rest of `playback`. Read `shakenfist-spice-renderer/src/channels/cursor.rs` (11 arms), `inputs.rs` (6 arms) and `playback.rs` (10 arms), plus `shakenfist-spice-protocol/src/messages/cursor.rs`, `inputs.rs` and `playback.rs`. For cursor, the interesting arms are `INIT`, `SET`, `MOVE`, `TRAIL`, `INVALIDATE_ONE` and the cursor cache: a server-chosen cache index and a server-chosen cursor width, height and hotspot all reach an allocation or an index. For inputs, `INIT` and `KEY_MODIFIERS`. For playback, everything phase 1 did not do: `MODE`, `LATENCY`, `VOLUME`, `MUTE`, `STOP`, and the `DATA` arm's own fields. Three things are already settled and must be recorded as such rather than re-litigated: `START`'s channel count and frequency are `bounded` by `PlaybackStart::playable` (`shakenfist-spice-protocol/src/messages/playback.rs:72-75`); `format` is `narrow` for the reasons in decision 4 of this plan, which the row should cite; and `PLAYBACK_VOLUME` is recorded for bug reports and never applied, with ryll's own `VolumeControl` clamping to 0-100 -- confirm both halves of that in `channels/volume.rs` and record it, because the master plan asserts it. Append one `### Cursor, inputs and playback` section. **Change no code** |
| 2d | high | opus | none | Inventory `usbredir`, `webdav`, the message verbs they carry, the arms every channel shares, and the link handshake. Read `shakenfist-spice-renderer/src/channels/usbredir.rs` and `webdav.rs`, `shakenfist-spice-renderer/src/webdav/`, the `shakenfist-spice-usbredir` crate, and `shakenfist-spice-protocol/src/link.rs`. Note before you start: there is no `port` or `spicevmc` channel in ryll -- `session.rs:1310-1313` links `Port`, `Record`, `Tunnel` and `Smartcard` as `Skip("not supported")`, so `spicevmc_server::DATA`/`COMPRESSED_DATA` and `port_server::INIT`/`EVENT` are arms of these two channels and nothing else. Cover: the LZ4 decompression of `COMPRESSED_DATA` (a server-chosen uncompressed size is the classic decompression bomb -- find the cap or report its absence), the usbredir device and endpoint indices that select into ryll's device tables, the usbredir hello version string (already sanitised at `channels/usbredir.rs:1126`), and webdav's HTTP framing. Then the arms every channel shares: `PING` (id and timestamp), `SET_ACK` (generation and window -- a server-chosen ack window that sizes anything is a row), `NOTIFY` (one row, pointing at phase 1), and `DISCONNECTING`. Then the link handshake in `link.rs`: `num_common_caps`, `num_channel_caps` and `caps_offset` are read at `link.rs:287-302` and bounded by `MAX_CAP_WORDS` -- verify that and the `sub_reader` offset arithmetic. Append one `### usbredir, webdav, shared arms and the handshake` section. **Change no code** |
| 2e | high | opus | none | Inventory the text half: every server-supplied string that reaches a log, a UI label, a snapshot, a bug report or a third party, across all channels. Phase 1 swept `from_utf8_lossy` and that grep is confirmed clean, so this step's job is the text it does *not* find: a field a parser stores as a `String` or `&str` by any other route. Grep the four crates for `String::from_utf8`, `str::from_utf8`, `from_utf8_unchecked`, `to_string_lossy`, `CStr`, and every struct field of type `String` or `Cow<str>` in `shakenfist-spice-protocol/src/messages/` and `link.rs`, then for each ask where the value came from and where it goes. Apply decision 2's verdicts, where `bounded` means "passed through `shakenfist_spice_protocol::text::sanitise_untrusted` before it is rendered". Read `STYLEGUIDE.md:357-383` ("Server-supplied text") first, including its stated exception for `shakenfist-spice-usbredir`, which cannot depend on the protocol crate. Record, as `narrow` with the reasoning from decision 3 of this plan, the two deprecated character ranges that decision names (`U+FFF9`-`U+FFFB` and `U+E0001`); do not widen `is_refused`. Also check the capture and bug-report paths: `STYLEGUIDE.md` says a capture that records message bytes verbatim is not rendering them and does not sanitise, so confirm the bug report renders only sanitised text and record where it does not. Append one `### Server-supplied text` section. **Change no code** |
| 2f | high | opus | none | Assemble. Merge the five sections written by steps 2a-2e into one table in `docs/plans/PLAN-untrusted-value-sweep-phase-02-inventory.md` under a single `## The inventory` heading, keeping the per-channel subsections as the table's row groups, and deduplicate the rows that appear in more than one section (`NOTIFY` is handled by seven channels and is one row, not seven). Then write three things the later phases consume: (i) a verdict count -- how many `bounded`, `narrow`, `open` -- which is the number the whole phase exists to produce; (ii) a *Worklist for phase 3* section listing each `open` row in the order it should be closed, each naming the refusal site (the arm, by `file:line`), the predicate's home in the protocol crate, and the snapshot counter name it will need, following the `PlaybackStart::playable` / `starts_refused` pattern; (iii) a *What phase 5's guard has to catch* section, one line per `open` row, phrased as the property a handler-level fuzz or property target would assert -- do not design the guard, which is phase 5's and depends on its open questions 1 and 2. Finally, state in one sentence whether the inventory means "three or thirty", which is the master plan's own question for this phase. **Change no code** |

## Risks and mitigations

* **A sub-agent fixes something.** The single most likely failure:
  a step finds a missing bound in a 30-line arm and closes it,
  because that is the obvious thing to do. Every brief says
  "change no code" in bold. Mitigation: the management session
  runs `git diff --name-only develop` after every step and
  rejects the step if it names anything outside `docs/plans/`.
  That is a done-criterion below, not a habit.
* **The sweep rationalises.** "Probably fine" rows get written as
  `narrow` because `open` implies work. Mitigation: decision 2
  gives `narrow` a burden of proof -- the cell must name the uses
  that make the value harmless -- and the management session
  spot-checks three `narrow` rows per step against the cited
  lines. A `narrow` row whose cell only restates the type is sent
  back.
* **The inventory is wrong in the quiet direction and nobody
  notices.** A missed field reads exactly like a field that was
  judged safe. Mitigation: coverage is measured mechanically, not
  claimed. The done criteria below count the dispatch arms in each
  channel and require that the inventory account for every one,
  including the arms whose answer is "this arm stores nothing".
* **Rows go stale between this phase and phase 3.** Other work
  lands on `develop` meanwhile; `display.rs` is under active
  change by the app-split and stream-caps plans. Mitigation: every
  row cites `file:line` *and* the inventory records the `develop`
  commit it was measured at, so phase 3 can re-anchor with a grep
  rather than guessing whether a line moved or a check appeared.
* **The gateway hold (decision 6) swallows a row.** A held row
  that is only in a hand-back message is a row that can be
  forgotten. Mitigation: this file names the count of held rows
  even though it does not describe them, and `plan-blockers`
  records the hold against this plan so the session-start scan
  reports it.

## Definition of done

* Every server message arm in every linked channel is accounted
  for in the inventory, including the arms that store nothing.
  This command prints the arm count per channel, and each
  channel's row group accounts for that many arms:

  ```
  for f in main_channel display cursor inputs playback usbredir webdav; do
      printf '%s: ' "$f"
      grep -cE '^\s+[a-z_]+_server::[A-Z_0-9]+ =>' \
          shakenfist-spice-renderer/src/channels/$f.rs
  done
  ```

  Measured on `cc7c7f6` that is main 13, display 29, cursor 11,
  inputs 6, playback 10, usbredir 5, webdav 5: 79 arms covering 82
  message verbs, because three arms match two verbs each. If the
  count has moved when the phase runs, the new count is what must
  be accounted for, and the inventory says so.
* Every row has a verdict from exactly the vocabulary in decision
  2, and a citation of the form `path:line`. This command prints
  nothing:

  ```
  awk -F'|' '/^\| / && NF > 3 && $0 !~ /Channel *\|/ && $0 !~ /^\|[- ]*\|/ \
      { if ($0 !~ /(bounded|narrow|open)/ || $0 !~ /[a-z_/.]+\.rs:[0-9]+/) print }' \
      docs/plans/PLAN-untrusted-value-sweep-phase-02-inventory.md
  ```
* No row's verdict cell is `narrow` with nothing but a type name
  as its justification. Checked by reading, on three rows per
  step, against the cited lines.
* The inventory states the `develop` commit it was measured at,
  and the verdict counts: *N* `bounded`, *N* `narrow`, *N* `open`.
* A *Worklist for phase 3* section exists and has one entry per
  `open` row, each naming an arm by `file:line`, a predicate name
  and a counter name. If there are no `open` rows, the section
  says so in one sentence and phase 3 closes on that -- the master
  plan already provides for a clean inventory being a real result.
* A *What phase 5's guard has to catch* section exists with one
  line per `open` row.
* `git diff --name-only develop` lists only
  `docs/plans/PLAN-untrusted-value-sweep.md`,
  `docs/plans/PLAN-untrusted-value-sweep-phase-02-inventory.md`
  and `docs/plans/index.md`. No `.rs` file, no `Cargo.toml`, no
  `docs/` page outside `docs/plans/`.
* The master plan's *Future work* carries the three items this
  phase deferred: the two deprecated character ranges (decision
  3), the `format`/`MODE` audio-correctness question (decision 4),
  and the `NOTIFY` log-volume pointer to #436 (decision 5). Step
  2f writes these; the two survey corrections, the phase 1
  `Complete`/`f452676` row and the phase 2 link are already in
  place from the planning commits.
* The master plan's invisible-character question is marked
  answered in its phase 2 section, with decision 3's answer. Step
  2f writes this.
* `docs/plans/index.md`'s row for this plan links this phase file
  and its description reflects what the survey found.
* `pre-commit run --all-files` passes.
* No code changed, so `make test` is not a criterion for this
  phase. It is run once at the end anyway, to prove the tree is
  the tree.

## Back brief

Before executing any step of this plan, back brief the operator on
your understanding of it and how the work you intend to do aligns
with it.

**There is one gate, before step 2f.** Assembly is cheap to
propose and expensive to redo: once five sections are merged,
deduplicated and renumbered into one table, re-deciding the
verdict vocabulary or the column set means rewriting every row.
So after 2a-2e and before 2f, show the operator the five sections'
raw verdict counts and one representative row of each verdict,
and confirm the vocabulary survived contact with the code. If a
step found it needed a fourth verdict, that is a decision for the
operator, not a thing to introduce during assembly.

Two things worth confirming before step 2a starts:

* That decision 6 is the disposition the operator wants for a
  gateway row, given the repository already holds the RDP
  frontend's phase 7 findings unpushed for a related reason.
* That decision 3 -- invisible characters stay passed -- is
  accepted as the answer to the master plan's question, rather
  than something to revisit once the inventory shows how much
  text actually reaches a human.
