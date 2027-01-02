# Splitting the display.rs files, phase 3: renderer modules

Master plan: [PLAN-display-split.md](PLAN-display-split.md).

**Planning effort:** medium. **Review effort:** medium; the move is
checked by script, so read the headers, the visibility changes and the
two commits which are not moves.

Line numbers below are those of `channels/display.rs` at `8a607543`.

## Scope

In: moving every function, method, type and constant that already stands
alone out of `shakenfist-spice-renderer/src/channels/display.rs` into
seven child modules; the imports and docs that follow; and the comment
tidying the review of #1016 suggested for the test files.

Out: `handle_message`, which is not edited (phase 4); any change inside
a function body (phase 5); `stream_compositing.rs`, whose review mark is
live; and the uncounted pixmap refusals (phase 5).

## What the survey found

The split was applied to a scratch copy and compiled, so what follows
was tried rather than predicted. The commit that adds this file corrects
points 1 to 4 in the master plan.

1. **`display.rs` stays over the 850-line target until phase 4.** It
   comes out near 1,360 lines. The stream arms phase 4 moves are 578 of
   them. It is under the ratchet's 1,500, so its baseline entry goes now.
2. **Two of the four pointers the master plan lists stay right.**
   `traffic.rs:12` names `process_messages`, which does not move, and
   `snapshots.rs:26` names the `STREAM_DATA` arm, which phase 4 moves.
   `ARCHITECTURE.md:289` and `docs/reading-guide.md:177-181` do need
   updating. The latter also calls `display.rs` the largest handler,
   which `main_channel.rs` already is.
3. **The tests need one set of imports, not one per file.** Every test
   file has `use super::*;`, so names imported in `tests.rs` reach them
   all.
4. **More than `StreamState` needs visible fields.** `AlphaBlend`'s
   eight do too.
5. **One doc link breaks**, [`Unpainted::bit`] on `StreamState` (82),
   because its new file does not import `Unpainted`. `make lint` denies
   broken links in this crate, so it is caught.
6. **Log targets change, and nothing matches on them.** Seven direct
   log calls move, so their target gains a suffix such as
   `channels::display::images`. ryll filters by crate name and prints no
   target.

Every other reference to `display.rs` in the docs, the audit scripts and
other crates is by file name and stays right. No `cfg` attribute moves.
No open pull request touches the file.

### The partition

| File | Lines moved | Size |
|---|---|---:|
| `telemetry.rs` | 110-112, 128-147, 267-338, 3436-3584 | 253 |
| `send.rs` | 181-218, 1220-1240, 1308-1380, 3650-3691 | 190 |
| `stream_report.rs` | 148-173, 219-266, 3585-3649 | 148 |
| `streams.rs` | 47-109, 113-127, 174-180, 466-501, 1117-1206 | 223 |
| `draw_decode.rs` | 339-361, 530-786 | 289 |
| `images.rs` | 362-434, 817-886, 2487-3151 | 836 |
| `draw_ops.rs` | 435-453, 787-816, 2324-2486, 3152-3435 | 517 |
| `display.rs` keeps | the rest | ~1,360 |

Methods go in an `impl DisplayChannel` block in their new file.

## Decisions

1. **What two children share stays in the parent**: `ltrb` (454-465)
   and `event_clip` (502-529), as `write_sized_bytes` did in phase 1.
   Putting `event_clip` in `draw_ops.rs`, where four of its five callers
   are, would make that file and `images.rs` import each other.
2. **The ACK interval ring goes to `telemetry.rs`**, not `send.rs`. It
   exists for the snapshot, and its tests are in `tests/telemetry.rs`.
3. **`is_kept_for_later` goes to `draw_decode.rs`** although its caller
   is in `draw_ops.rs`. `AlphaBlend`'s doc links to it from there.
4. **Helpers only phase 4's code calls move now**, such as `StreamState`,
   `warn_if_h264_never_decodes` and `clamp_stream_report_params`.
   `display.rs` imports them back until their callers follow. This
   leaves some odd imports for one phase, and keeps phase 4 to the
   stream arms alone.
5. **Tests import once, by name, in `tests.rs`.** Globs would compile,
   but `streams::*` is unused without `h264-decode`, and names show what
   the tests reach into. It also leaves `stream_compositing.rs` alone.
6. **Visibility is `pub(super)` only where something outside the file
   needs it.** These stay private: `MAX_SNAPSHOT_IMAGE_CACHE_IDS`,
   `SNAPSHOT_SEND_PUBLISH_MIN_INTERVAL`, `MAX_RECENT_DESTROYED_STREAMS`,
   `GLZ_STREAM_FIXED_OVERHEAD`, `PRIMARY_SURFACE_ID`,
   `mjpeg_duration_stats`, `log_draw_base_if_verbose`, `read_draw_base`,
   `warn_null_src_bitmap`, `warn_short_img_desc`, `build_image_event`,
   and the methods `send`, `handle_draw_solid_fill`,
   `decode_copy_image_and_emit` and `decode_image_at_offset_and_emit`.
   `supported_h264_offer` stays `pub(crate)`, re-exported from
   `display.rs` so that `session.rs` is not touched.
7. **Take four of #1016's review suggestions, in one commit before the
   moves**: say in `image_cache.rs`'s doc that it holds the blend tests
   too; fold the banners of `images.rs` and `link_up.rs` that repeat the
   file's doc into it; group the `mod` lines in `tests.rs`; and wrap the
   long doc line in `dispatch.rs`. They were not recorded anywhere else.
   The fifth, regrouping the truncated JPEG test, is declined: it
   already sits beside its sibling, as the reviewer noted.

## Step plan

The steps run in order in one tree, and one sub-agent can carry 3b to
3d. Each commit builds and passes tests, so each move brings its own
lines of `tests.rs` imports and drops what `display.rs` no longer uses.

| Step | Effort | Model | Isolation | Brief for sub-agent |
|------|--------|-------|-----------|---------------------|
| 3a | low | sonnet | none | Decision 7, in `display/tests.rs` and the four test files. Comments and the order of `mod` and `use` lines only. Keep every reason the banners give. Commit: `Tidy the display test files' headers.` |
| 3b | medium | sonnet | none | Create `telemetry.rs`, `send.rs`, `stream_report.rs` and `streams.rs`, in that order, one commit each. Cut whole spans from `8a607543`, in order, adding only `pub(super)` (decision 6), a one or two line `//!`, the `use` lines and the `impl` wrapper. Give `StreamState`'s fields `pub(super)`. Retarget its doc link as [`Unpainted::bit`]`(crate::channels::stream_compose::Unpainted::bit)`. Gate the test import of `H264_NO_PICTURE_WARN_FRAMES` with `#[cfg(feature = "h264-decode")]`, or the slim clippy run fails. Commits: `Move display's telemetry to a module.` and so on. |
| 3c | medium | sonnet | none | The same for `draw_decode.rs`, with `pub(super)` on `AlphaBlend`'s fields. |
| 3d | medium | sonnet | none | The same for `images.rs`, then `draw_ops.rs`. The `#[expect(clippy::too_many_lines)]` moves with `decode_image_and_emit`. Merge new test imports into the existing `use` lines for the same path. |
| 3e | low | sonnet | none | Make the first line of `display.rs` a `//!` saying what the file keeps and naming its children. Update `ARCHITECTURE.md:289` and `docs/reading-guide.md:177-181`, in the style of their neighbours. Delete the `channels/display.rs` line from `tools/source-size-baseline` by hand. Commit: `Document the display channel's modules.` |

### Test imports

What `tests.rs` needs by the end, beyond what it has:

| From | Names |
|---|---|
| `super::telemetry` | `push_ack_interval`, `recent_decode_duration_stats`, `RECENT_ACK_INTERVALS_CAP` |
| `super::send` | `preferred_video_codecs` |
| `super::stream_report` | the four `STREAM_REPORT_*` constants |
| `super::streams` | `H264_NO_PICTURE_WARN_FRAMES`, gated |
| `super::draw_decode` | the seven `decode_*` functions, the six `*Outcome` types, `AlphaBlend` |
| `super::images` | `glz_stream_limit`, `inflate_glz_stream`, `InflateGlzError` |
| `constants` | `bitmap_flags`, `bitmap_fmt`, `ropd` |
| `messages` | `BinaryData`, `BitmapHeader`, `ImageDescriptor`, `SpiceBlackness` |
| protocol crate | `parse::read_u32_le`, `ImageType`, `IMAGE_FLAGS_CACHE_ME`, `IMAGE_FLAGS_CACHE_REPLACE_ME` |

In `tests.rs`, `super::images` is `display::images`. In a file under
`tests/` it would be `tests::images`.

## Checking the move

`BASE` is `8a607543`, or the last commit before step 3b if `display.rs`
has changed; the spans then need deriving again. This compares each span
with its new file, in order, and what stays with `display.rs`. It can
run after any commit: modules that do not exist yet count as staying.
What is left over should be only docs, `use`, `mod` and `impl` lines. On
the scratch copy it passed the faithful split, and caught one altered
operator and one deleted line.

```python
import os, re, subprocess, sys
D = 'shakenfist-spice-renderer/src/channels/display'
SPANS = {
    'telemetry': [(110, 112), (128, 147), (267, 338), (3436, 3584)],
    'send': [(181, 218), (1220, 1240), (1308, 1380), (3650, 3691)],
    'stream_report': [(148, 173), (219, 266), (3585, 3649)],
    'streams': [(47, 109), (113, 127), (174, 180), (466, 501), (1117, 1206)],
    'draw_decode': [(339, 361), (530, 786)],
    'images': [(362, 434), (817, 886), (2487, 3151)],
    'draw_ops': [(435, 453), (787, 816), (2324, 2486), (3152, 3435)],
}
LINK = '(crate::channels::stream_compose::Unpainted::bit)'
# Drop what rustfmt, pub(super) and the one retargeted link may change.
def norm(s):
    return re.sub(r',(?=[)\]}])', '', re.sub(r'\s+|pub\(super\) ', '', s.replace(LINK, '')))

base = subprocess.check_output(['git', 'show', f'{sys.argv[1]}:{D}.rs'], text=True).split('\n')
moved = sorted(n for m, v in SPANS.items() if os.path.exists(f'{D}/{m}.rs') for a, b in v for n in range(a, b + 1))
assert len(moved) == len(set(moved)), 'spans overlap'
# What stays in display.rs: everything after the imports that has not moved.
stay, gone = [], set(moved)
for n in range(47, len(base)):
    if n not in gone:
        if stay and stay[-1][1] == n - 1:
            stay[-1] = (stay[-1][0], n)
        else:
            stay.append((n, n))
bad = False
for name, spans in [('', stay)] + [(f'/{m}', v) for m, v in SPANS.items()]:
    if not os.path.exists(f'{D}{name}.rs'):
        print(f'{name}: not moved yet')
        continue
    rest, at = norm(open(f'{D}{name}.rs').read()), 0
    for a, b in spans:
        want = norm('\n'.join(base[a - 1:b]))
        found = rest.find(want, at)
        if found < 0:
            bad = True
            print(f'{name}: {a}-{b} missing, altered or out of order')
            continue
        at, rest = found, rest[:found] + rest[found + len(want):]
    print(f'display{name}.rs: left over: {rest}')
sys.exit(bad)
```

The test names must be identical before and after, across the whole
workspace. This lists them:

```bash
make fetch target-dir
eval "$(make -s print-DOCKER_RUN_OFFLINE) ryll-dev \
    cargo test --frozen --workspace --features \
    shakenfist-spice-compression/encode,ryll/rdp,shakenfist-spice-renderer/harness \
    -- --list" | sed -n 's/: test$//p' | sort
```

Then `pre-commit run --all-files`, `make lint`, `make test` and, on a
clean tree, `make package-check`. `make lint` is the one that compiles
the slim feature sets and checks doc links.

## Risks and mitigations

* **A mistake inside a moved body.** These are production code paths
  fed by a hostile server. The script compares every line, and the
  management session runs it after each commit, not only at the end.
* **Visibility grows further than needed.** The compiler does not say
  when `pub(super)` is unnecessary. The management session compares the
  items left private with decision 6.
* **An import is unused in one feature set only.** `make lint` runs
  before each commit is accepted, not only default-feature clippy.
* **Another pull request edits the file.** The management session checks
  open pull requests for this path before step 3b and before the push.

## Definition of done

- [x] The script exits 0, and only docs, `use`, `mod` and `impl` lines
      are left over.
- [x] The test name lists are identical.
- [x] `handle_message` is byte-identical to `8a607543`.
- [x] No file under `display/` is over 850 lines, and `display.rs` is
      under 1,500.
- [x] The items in decision 6 are private, and `session.rs` and
      `stream_compositing.rs` are unchanged.
- [x] `channels/display.rs` is gone from `tools/source-size-baseline`,
      and no other entry changed.
- [x] `ARCHITECTURE.md` and `docs/reading-guide.md` name the children,
      and neither calls `display.rs` the largest handler.
- [x] Pre-commit, `make lint`, `make test` and `make package-check`
      pass.

## Execution notes

* 2027-01-02 (AEDT): `display.rs` still matched `8a607543`. The operator
  confirmed decision 7, so the test tidying is in this pull request, and
  said it may be opened once every check below passes.
* One sub-agent carried 3b to 3d. Each of its seven commits passed
  `make lint`, the renderer's 823 tests and the script on its own.
* The reading guide also said that `display.rs` owns the GLZ dictionary.
  `session.rs` creates it for every display channel to share, so step 3e
  corrected that too.
* Checked on 2027-01-02 on top of `8a607543`: `make test` passed 2,312
  tests, and the two lists of 2,314 test names are identical.

## Back brief

Before step 3a, confirm that `display.rs` still matches `8a607543`. Ask
whether decision 7's tidying belongs in this pull request, and whether
to push and open it once the definition of done passes.
