# Project History and Deterministic Rendering

Project source and declared media remain authoritative. Crump records local publication history in SQLite and preserves the exact source and media bytes used for each Active Revision. Playback and rendering load those preserved bytes.

## Revision identity

For an asset-free Project, a Revision ID remains the original `crump-project-source-v1` SHA-256 over the sorted set of normalized Project-relative source paths plus each file's exact bytes. This preserves every pre-media revision. When media is declared, the `crump-project-content-v1` identity additionally includes each sorted normalized asset path, exact byte length, and lowercase SHA-256. Path and length boundaries make concatenation ambiguity impossible. Formatting, comments, declarations, and media bytes therefore all participate in Candidate/Active identity.

Imports are canonicalized beneath their allowed root before hashing: ordinary imports beneath the Project, and `library:name` imports beneath the personal Instrument library (or an exact Project-local materialization). Personal-library use is never implicit: it must appear as a readable import, and publication snapshots the exact imported bytes. History Restore materializes those bytes inside the Project so the restored state no longer depends on later library changes.

## Metadata layout

```text
project/
├── project.crump
├── instruments/*.crump
└── .crump/
    ├── .gitignore
    ├── lock
    ├── objects/
    │   └── ab/cdef…         # exact bytes, addressed by lowercase SHA-256
    └── history.db
```

The store writes a `.gitignore` containing exactly `*\n`. Set `CRUMP_HISTORY_DIR` to an absolute path to use a dedicated history directory for this Project. Every store records the canonical Project root that owns it. A default `.crump/` lives inside its Project, so opening it rebinds to the current root (moved or copied Projects keep working). An overridden store must belong to the opening Project or be new, so a globally exported override, or one pointed at another Project's `.crump/`, fails loudly instead of mixing histories. History is local to the machine. To preserve it in a backup, copy the entire store after closing Crump, along with the Project's source and declared media.

The bundled SQLite database uses a rollback journal (`journal_mode=DELETE`), `synchronous=FULL`, foreign keys, and `PRAGMA user_version` for schema versioning. SQLite creates a transient `history.db-journal` only while a transaction is in flight. WAL is deliberately not used: the store is held under an exclusive lock, so WAL's concurrent readers add nothing, and its `-wal` file appearing on every open and vanishing on every close would look like a History change to the workspace watcher. The database stores entries and their relationships, per-revision tree manifests, the Active entry, and a pending working-file recovery journal. Source and media share the same object store. Each manifest maps Project-relative paths to file kind, hash, and byte length. Crump verifies lengths and hashes when it reads objects.

The old `.crump/history/snapshots` layout must be deleted before opening the Project with this version. Deleting `.crump/` removes local history and its Active pointer.

## Publication transaction

A publication holds an exclusive store lock. Crump first recovers any pending working-file transaction, then validates the Candidate and publication provenance. It verifies existing objects or writes new objects through sibling temporary files, syncing the bytes before rename and syncing the containing directory afterward.

A single SQLite transaction inserts the tree if needed, appends the entry, and updates Active. The database commit makes the entire publication visible. Interruption before the commit preserves the previous Active entry. Any newly written objects without a tree reference can be collected later.

Restore and source-edit operations persist a journal of before and after manifests before writing working files. On startup Crump uses the committed Active entry to select and reconcile the before or after state, then clears the journal. The journal references objects by hash.

An invalid Candidate leaves the previous Active pointer unchanged. A publication of a revision that is already Active is a conflict rather than a duplicate action.

## History entries

Each entry records:

- schema and monotonic local sequence;
- exact revision and parent identity;
- RFC 3339 UTC timestamp;
- Human, Agent, or System actor;
- concise summary and explanation;
- optional restore source.

`history list` and `history show` derive changed paths, before and after hashes, and changed-line counts from the trees. Binary media changes report zero lines. `history diff` derives exact source diffs. History is an action log, so multiple entries may intentionally point to the same content revision (for example, restore).

## Collaboration

Git is the shared history for Project source and media. The self-ignoring
`.crump/` directory is a local journal. Pulling changes updates the Candidate.
Publishing those changes still follows the ordinary Candidate-to-Active rules.

Entries record `git_head` and `git_branch` when Git context is available.
A detached HEAD has a null branch. If adjacent entries record different
commits, History shows the two SHAs and up to 20 locally available commits
that touched paths under the Project root. The commit list is computed when
History is read. The GUI shows the first commit and reveals the list on hover.

Use `crump --project ./song history commit-message` or **Copy Git commit
message** in the History view to draft a subject and provenance bullets.
The draft starts after the latest entry at the current HEAD that has a
later publication. If there is no such baseline, it starts after the
latest entry at a different known HEAD, or uses up to the last 20
publications when neither baseline exists. Git commits are a separate action.

## Restore

```bash
crump history restore 000000000003 \
  --actor "$USER" \
  --explanation "Return to the sparse middle section"
```

Restore copies the selected exact source set and content-addressed media bytes into one journaled transaction, atomically removes declared files not present in that snapshot, validates the reconstructed Project from those bytes, and publishes it as a **new** entry with `restored_from`. Existing entries, snapshots, and immutable blobs remain unchanged. Startup recovery resolves an interrupted source-and-media transaction to the complete pre-commit or post-commit state.

This is durable Project History, not session-only undo/redo. Routine Production View changes are separate entries, so selecting and restoring an earlier action provides the normal reversible workflow.

## Runtime admission

Project Publication requires the Offline profile, which keeps the structural
limits and caps one runtime at 1 GiB. CRV092 names exceeded Offline limits and
blocks publication. CRV093 reports exceeded Live limits on a Project that can
publish, render, and bounce. Live playback and realtime qualification account
for the memory and per-frame work of overlapping runtimes during publication.
See [ADR 0030](adr/0030-live-and-offline-runtime-admission.md).

## Track Freeze cache

Track Freeze is a source edit and follows the normal History publication and
Restore workflow. The workspace captures disposable pre-fader audio under
`.crump/freeze/` in the background, and `crump play` waits for a missing capture.
A capture is keyed by the frozen Track's captured inputs and an engine
fingerprint, so edits elsewhere and client-only rebuilds keep it valid. The cache is safe to delete between preparations and
is excluded from source snapshots, Media Assets, and Revision identity.
Offline render and bounce ignore Track Freeze. Comparing delivery WAVs across
a freeze-only edit yields identical bytes. The manifest's Revision ID reflects
the source edit.

## Render range

The offline Render Range is explicit and finite:

```text
[Song zero, Song end + render_tail)
```

`Song end` is the arrangement boundary. `render_tail` is authored Project data (`render_tail DURATION [append|wrap]`), converted deterministically to frames, and capped by validation. Events cannot begin at or after Song end. Release/envelope/effect state may continue through the tail; offline processing stops at `Song end + render_tail`.

The tail policy governs how rendered tail frames are combined into the finalized WAV:

- `append` (default): output retains every rendered frame (`frame_count = arrangement_frames + render_tail_frames`).
- `wrap`: every frame at or after `arrangement_frames` is summed modulo `arrangement_frames` back onto frame `0` onward, repeating if `render_tail_frames > arrangement_frames`, so the output length equals `arrangement_frames` exactly and loops seamlessly without cutting off reverb or delay tails. Selected stems are latency-aligned to Master and wrapped identically so aligned stems reconstruct Master under wrap just as under append.

Because Master processing (including any Master `limiter`) runs before tail folding, summing the wrapped tail back onto the start of the loop can raise the wrapped sample peak above the pre-wrap peak or limiter ceiling. Crump does not apply hidden post-wrap limiting or normalization: instead, wrap renders record `pre_wrap_peak` and `wrap_peak_exceeded` in `manifest.json`, run finalized analysis on the wrapped WAV bytes, and emit a warning from `crump render` when `wrap_peak_exceeded` is true so the producer can explicitly adjust Master headroom or limiter ceiling in source.

## Output bundle

```bash
crump render --output render/master --plan
crump render --output render/master
crump render --output render/loop --tail wrap
```

The non-mutating `--plan` form reports the exact Active start, arrangement end, tail, exclusive end, effective tail policy (`append` or `wrap`), output frame count, sample rate, duration, destination state, and replacement/conflict consequence without creating directories or artifacts. `--tail append|wrap` overrides the Project's authored `render_tail` policy for that render invocation without modifying source.

A complete bundle contains:

```text
render/master/
├── master.wav
├── stem-track-lead-post_fader.wav   # only when requested
├── stem-group-music-post_fader.wav  # only when requested
└── manifest.json
```

The WAV is stereo 48 kHz IEEE 32-bit little-endian float. It contains authored output without the monitoring limiter. Any non-finite sample aborts publication and identifies the frame. After finalization and `fsync`, Crump reopens the WAV and derives delivery analysis from the decoded written artifact rather than trusting the in-memory bus.

The manifest includes:

- render schema version (currently 3) and Project ID;
- exact rendered Active Revision;
- Crump package version and running executable SHA-256;
- target OS/architecture and reference-environment flag;
- sample rate, channel count, and sample format;
- arrangement frames, render tail frames, `tail_policy` (`append` or `wrap`), and finalized output `frame_count`;
- exact duration, backward-compatible linear sample peak, and for `wrap` renders `pre_wrap_peak` plus `wrap_peak_exceeded`;
- finalized-file sample peak/dBFS and fixed 4× reconstructed true peak/dBTP;
- K-weighted gated integrated loudness, maximum three-second short-term loudness, and loudness range;
- unweighted stereo `rms_dbfs` over the full artifact and `active_rms_dbfs` over sounding 400 ms blocks (100 ms steps) gated at `-60.0 dBFS` (`active_rms_gate_dbfs`, `active_rms_method`);
- per-channel DC offset, clipped sample/frame counts, non-finite count, and analyzed frame count;
- mono envelope timing, spectral summaries and centroid series, and fundamental estimates with a pitch series;
- each selected stem's durable Track/Group owner, pre/post tap, deterministic filename, Master-alignment delay, inclusion policy, format/layout/frame count, finalized-file analysis (including `rms_dbfs` and `active_rms_dbfs`), and exact WAV hash; and
- SHA-256 of the complete Master WAV bytes.

Silence or an artifact too short for a required loudness window is represented by `null`, not a fabricated finite LUFS or dBFS value. Integrated loudness uses 400 ms windows at 100 ms steps with the BS.1770-derived absolute and relative gates. Short-term loudness uses three-second windows at 100 ms steps. Loudness Range first applies its `−70 LUFS` absolute gate, derives a separate `−20 LU` relative gate from the absolute-gated short-term mean, and reports the nearest 10th-to-95th-percentile span. Active RMS (`active_rms_dbfs`, method `crump-rms-400ms-100ms-gate-60dbfs-v1`) computes unweighted stereo RMS over only those 400 ms blocks (100 ms steps) whose block RMS is at or above `-60.0 dBFS`, so sparse parts are measured only while sounding rather than diluted by rests. New manifests embed analysis schema 4, which includes the mono measurements and their method identities described in the [CLI rendering reference](cli-and-agents.md#rendering). The custom reconstruction kernel is named separately. The analysis passes the official EBU steady-tone loudness tolerance and true-peak cases 15–19. The complete official signal set and transient true-peak cases 20–23 have not been executed; see [the primary-source review](research/finalized-audio-analysis.md). These are measurements only: Crump applies no hidden normalization and does not reject creative output against a universal loudness target. Full-scale sample crossings are reported as clipping rather than silently changed; non-finite output remains a publication failure.

A requested Stem uses `--stem track/ID:pre_fader|post_fader` or `--stem group/ID:pre_fader|post_fader`. Both taps include upstream main routing and processing through the selected owner's inserts. The post-fader tap additionally includes its gain, panner, and Mute. Outgoing Send branches and downstream Group, Return, or Master processing are excluded. Every Stem receives deterministic initial zero padding equal to Master output latency minus selected-tap latency (and wraps identically under `tail_policy: "wrap"`), and every file has the exact Master frame count. Fixed-size capture blocks are written to raw staging shards containing at most 16 Stems each, then each shard is streamed into at most 16 aligned WAV writers (or folded modulo `arrangement_frames` in bounded memory when wrapping). This bounds open Stem descriptors and avoids multiplying long latency by the selected-Stem count in memory. A maximum admitted 192-Stem fixture exercises all Track/Group taps, and an injected post-spool failure proves preservation of the prior destination plus staging cleanup. These semantics make stems sample-aligned without claiming that an arbitrary incomplete selection reconstructs the processed Master.

The CLI response additionally returns SHA-256 of the exact manifest bytes and reports whether current Candidate and rendered Active identities match.

## Atomic render publication

Crump first rejects destinations that overlap Project source/history, symbolic-link destinations, non-directories, arbitrary non-render directories, and existing bundles whose manifest/artifact set, WAV hashes, formats, frame counts, or recomputed finalized-file analyses are inconsistent. It renders Master, every requested Stem, and the manifest into a unique sibling staging directory; finalizes, analyzes, hashes, and fsyncs every WAV; writes and fsyncs the manifest; and fsyncs the staging directory. Immediately before publication it reopens, hashes, and reanalyzes every artifact in any existing bundle. Bundles with analysis schema 3 are verified against their original stereo measurements before replacement. Publication then uses Linux `renameat2`:

- `NOREPLACE` publishes staging only if no destination won the race; or
- `EXCHANGE` atomically swaps complete staging and destination directories, after which the retired bundle is removed.

A reader therefore sees the old complete bundle or the new complete bundle. It does not see a new WAV paired with an old manifest, and Crump never recursively deletes an unrecognized destination. Staging remains on the same filesystem so directory exchange remains atomic. `--no-replace` fails if a destination already exists and leaves it unchanged.

A crash after an exchange can leave an unreferenced sibling `.rendering-*` directory containing the old complete bundle. This is safe residue, not a partial published master.

### Concurrent and interrupted renders

Any number of renders may run at once, in separate processes or threads, for one Project or many. Each stages into its own `.NAME.rendering-PID-COUNTER` directory beside its destination and holds an exclusive lock on that directory for as long as it runs. Checking an existing bundle and swapping a new one into place both happen under a lock on the destination's parent directory, so renders that finish together for one destination publish one after another; the last one wins and each reports success. Rendering itself holds no shared lock.

A render stopped by `SIGINT`, `SIGTERM`, or `SIGHUP` ends at the next block: it publishes nothing, removes its staging directory, and reports an `interrupted` failure. A render killed without the chance to clean up (`SIGKILL`, a crash, power loss) leaves its staging directory behind. The next render to the same destination removes such a directory when its name matches the staging pattern, the process named in it no longer exists, and nothing holds its lock; anything else is left alone.

The manifest's `executable_sha256` identifies the executable image the process is running, read once before rendering starts. Rebuilding or reinstalling Crump while a render is in progress therefore neither fails that render nor mislabels it with the new build.

## Determinism domain

Playback and render use the same semantic schedule and DSP implementation. Stable Event identities and random seeds derive from semantic Project/Event content; authored Track presentation order does not alter those identities. Event sorting, graph topology, voice stealing, drum/noise generation, sampler decode/resampling, finalized-file analysis, and WAV/manifest serialization are deterministic. Durable processor order, settings, and bypass are Authoritative Source and therefore affect both Active playback and render after publication. Audition target/path/range/loop, Solo, cue, pause, and transient processor bypass remain session-only monitoring state and are ignored by offline processing; repeated render tests prove that these overrides do not enter artifact identity. Playback and rendering support portable media identity/History, forward/reverse bounded-loop sampler playback, exact-Revision bounce, and exact-frame offline duration/pitch preparation. Media Tracks, realtime routed pitch, and formant preservation are unsupported.

Offline rendering uses several threads without changing a byte. A Track's source depends only on that Track's state and the frame's control values, so each Track's Instrument runs ahead on a worker thread while the calling thread runs the mix graph over the results in frame order. An Envelope Follower makes control values depend on mixed audio, so a Project that has one renders every frame on one thread. Tests compare every frame's Master, channel taps, and telemetry between the threaded and frame-by-frame paths, and compare whole bundles across thread counts.

The byte-identity promise is intentionally bounded. Repeated unchanged renders are expected to produce byte-identical WAV and manifest files only for the same:

- exact Project revision;
- render settings and range;
- Crump executable/build;
- 48 kHz sample rate; and
- documented Linux `amd64` comparison environment.

The manifest contains the executable hash and target facts needed to decide whether two renders are in the same comparison domain. Crump makes no bit-identity promise across versions, architectures, compiler outputs, or unsupported hosts.

## Verification

```bash
sha256sum render/master/master.wav render/master/manifest.json
crump inspect --json
```

For a deterministic comparison, render twice to separate destination names with the same executable, compare exact bytes with `cmp`, and archive both command responses plus host facts. See [Verification](verification.md).
