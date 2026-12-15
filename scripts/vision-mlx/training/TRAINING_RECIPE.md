# Site selector training

Use this experiment for repeated misses on a single approved profile and
origin. First compare a cold visit, retained memory and a named workflow.
If those already finish the task reliably, keep the ordinary workflow.
If the target is missing from the candidate window, improve retrieval first.
An index selector can choose only a supplied control.

## Check public navigation before collecting

From the repository root, point `BOBBY_PUBLIC_NAVIGATION` at a private JSON
array of approved public links. Each entry needs `source`, `purpose`, `label`,
the exact observed `href`, `method` (`follow` or `navigate`), the final
`destination` origin and path, and a `title` fragment. Use signed-out pages
and keep the file outside Git.

~~~sh
BOBBY_CHECK_SELECTOR_CORPUS=1 cargo test --locked -p runtime-tests \
  --test selector_live public_navigation -- --ignored --nocapture
~~~

The Rust writer and the Python reviewer share `scripts/vision-mlx/selector_labels.json`.
The writer trims each phrase and matches the entire string ignoring ASCII case.
The `common` group preserves the original vocabulary. Additional phrases apply
only to the declared link, button or task role. The writer emits canonical
spelling or `[redacted]`. Review requires the exact canonical phrase in its
allowed role. Keep the list limited to generic public interface text.

After destination verification, the check sends aggregate counts and the
four projected windows to a local Python process in memory. Unknown labels
keep their original positions. It writes no corpus and makes no model calls.

`corpus_inventory` counts all observed controls, including options present
in the snapshot. `recognized_controls` counts approved labels in their
declared roles. `recognized_unique_controls` counts the subset with no
ordinal and no repeated role and name anywhere in that observation. Only
counts cross the process boundary for controls outside the windows.

Compare the four window reports separately for the same visits.

- `corpus_quality` measures the semantic selector's original five choices.
- `corpus_grouped_quality` measures the current semantic prompt. It keeps
  the first ranked spelling of each role and name, ignoring case and
  whitespace differences. Repeated labels occupy one blocked slot. Later
  distinct labels fill the remaining slots. The selector checks the full
  observation for ambiguity before accepting a choice.
- `corpus_link_quality` measures the first five ranked links, including
  links without URLs and repeated destinations.
- `corpus_destination_quality` keeps the first enabled link for each distinct
  absolute HTTPS URL without embedded credentials. It fills up to five slots
  in the same ranking order. Queries and fragments remain part of the exact
  match. No URL or URL hash enters the selector prompt or Python report.

Both link reports count `distinct_destinations` under the same rules.
The public check compares the first retained destination's name and exact
URL with the reviewed entry before acting. It never searches for the answer
to fill a slot. A link can fall outside the original five. A missing URL or
duplicate destination can still hide a repeated name, so both reports use
the entire observation for label ambiguity. This comparison leaves the
serving selector unchanged.

Each report uses its own indices. Never reuse a position from one window
in another or group redacted labels together. A destination verified by
the browser cannot disambiguate a text-only choice.

Each window report counts unique, ambiguous and missing targets separately.
`distinct_recognized_controls` counts each approved role and name once per
window, even when repeated controls make that label ambiguous.
`vocabulary_ready` requires every displayed label and the task to survive
redaction. `label_and_vocabulary_ready` also requires a usable index and a
privacy check. Count a visit only once. Truncated observations and omitted
options limit coverage. Training still requires independent review, site
and visit evidence, and a held-out split.

An ordinal or repeated role and name can identify a collision beyond the
five displayed choices. The collector keeps the diagnostic
`visionTargetAmbiguous` without a target index. Exclude these decisions
from both positive and absence examples. A legacy record with neither
an ordinal nor a wider observation can only be checked within its window.
The V1 filter also excludes `prompt_conflict` when a label contradicts
the prompt's exact-name instruction.

## Capture an isolated run

Use a dedicated test profile and a private directory outside the checkout.
Agree on retention, deletion and a compute limit before capture. Keep unrelated
browsing out of this runtime. Add these fields to its existing vision settings.
Preserve the configured provider and use an absolute path.

```toml
[vision]
corpus_dir = "/absolute/private/selector"
corpus_mode = "structural"
```

```sh
bobby serve --vision --config "$PRIVATE/config.toml"
```

For an MCP stdio deployment use `bobby mcp-stdio --vision --config "$PRIVATE/config.toml"`
with its own bootstrap configuration. The principal needs `vision:assist`
and the session needs `executionPolicy.visionAssist`. Select a durable browser
profile for stable profile attribution. A successful deterministic lookup
produces no vision row. Remove `corpus_dir` and restart to stop capture.

| Path | Contents |
| --- | --- |
| `<corpus_dir>/vision-corpus.jsonl` in structural mode | `selector/1`, privacy version 1, opaque scope and run identifiers, candidate window, proposal and outcome. No image or raw URL. |
| Same engine path in default masked mode | Privacy-reduced diagnostics, including a masked frame when available. Keep separate from structural runs. |
| `<training_data_dir>/training_data.jsonl` | Optional masked proxy diagnostics controlled by `collect_training_data`. No independent outcome. |

Both collectors default to off. The proxy option `--collect-training-data`
belongs to setup or the proxy. It is invalid on `serve`. Structural storage
does not change what an image provider needs for inference.

From the repository root, exercise the real text provider on a disposable
Chromium fixture with an MLX Python environment and a local model snapshot.

```sh
BOBBY_SELECTOR_PYTHON="$PYTHON" BOBBY_SELECTOR_MODEL="$SNAPSHOT" \
  cargo test --locked -p runtime-tests --test selector_capture -- --ignored --nocapture
```

The fixture runs 15 visits with disposable Chromium profiles. The first two
check destination verification. One reaches a different URL from the one
requested. It must fail after one click and record `visionVerifyFailed`
without a target index. The reviewer rejects that stage for both target
and absence labels. The other visit must wait through an intermediate page
for the requested URL. Both checks stay outside the timing and receipt sets.

The remaining 13 visits cover five cases with recording off and on, two
recorded absences and a return to the validation layout. Each visit checks
the full accessibility snapshot against the fixture buttons and compares
the prompt window to those buttons.
Every distractor goes to a separate destination whose request count must
stay zero. For an absent control the selector must answer `-1` explicitly.

The verifier writes independent receipts and passes the frozen capture
through `review_corpus.py`. Expect eight reviewed records with five verified
targets and three confirmed absences. Two records go to training, one to
validation, two to unseen layouts and three to returning visits. The fixture
scores the selector's original answers separately from the receipts. A correct
answer on the validation layout counts toward accuracy on the return visit,
but that layout remains ineligible for routing. The fixture also runs the
training preflight with the local snapshot. Expect one target and one absence
in training and one target in validation. The fixture decodes the actual MLX
batches and checks every answer against the reviewed decisions. It rejects a
one-iteration budget, a changed budget under the same digest and a 32-token
limit. By default the test discards the files without fitting an adapter.

For an approved local fit, run the fixture with the extra flag below. It
uses two training steps and makes ten offline calls, scoring the same five
held-out decisions with the base model and the reloaded adapter. It verifies
that the weights changed, checks the artifact digests, and removes the
disposable adapter. No serving model changes. This small run checks the
training and reload path. It cannot establish a quality gain.

```sh
HF_HUB_OFFLINE=1 BOBBY_SELECTOR_FIT=1 \
  BOBBY_SELECTOR_PYTHON="$PYTHON" BOBBY_SELECTOR_MODEL="$SNAPSHOT" \
  cargo test --locked -p runtime-tests --test selector_capture verified_selector_capture -- --ignored --nocapture
```

For a wider comparison, replace `BOBBY_SELECTOR_FIT=1` with
`BOBBY_SELECTOR_FIT=challenge` in the same command. This runs 25 Chromium
visits, one two-step fit and 30 offline calls. Each model sees the original
five decisions and ten new cases. Each new task has two pages with five
buttons. The second page replaces only the correct button with a close match.
Chromium verifies the complete button lists and follows each present target
to its expected destination with vision disabled. These cases stay outside
the reviewed corpus, training and validation. Neither model chooses which
cases to score or clicks a button during replay.

The `challenge` JSON line reports raw selections and policy abstentions
separately. Only an explicit `-1` earns credit for absence. `fixed` and
`regressed` identify changes in correctness by pair ID and expected index.
Compare the first call separately from the median of the remaining nine
provider calls per model, in microseconds, excluding model loading. These
paired examples can reveal mistakes but cannot establish real-site gains.
The fixture deletes the adapter in both fit modes.

The V1 prompt version `BOBBY-VISION/1-structural-2` clarifies the requested
name when one exact label also starts a longer action. A conflicting
selection triggers a fallback. Offline scoring retains the raw answer.
Use matching prompt versions for training and shadow comparisons.

### Check conflicting follow actions without inference

For `follow`, the V1 provider and shadow scorer also check the selected
label for explicit English contradictions. Examples include preview versus
download, a different report month or format, a different order number,
the wrong notification channel, and incompatible schedule changes.
A frequency editor cannot stand in for a notification switch. A draft
preview alone cannot save changes or a file copy. Simple item removals
check amounts in the same unit, sizes and explicit model variants. A part
for a device and the device itself are separate choices. A page may offer
the right part for a different device and a different part for the right
device. Check both halves of the request, even when no exact match exists.
The rules also use parallel removal labels as evidence for word substitutions.
A pack of six and a six-pack describe the same quantity. Six packs describe
a line quantity. The selector checks device and accessory attributes
separately when both labels state that relationship. It recognizes common
shape, finish and wood variants, including phrases such as a circular seat.
The check can decline a proposal with zero confidence. It never chooses
another control. Missing information and unfamiliar wording can still
leave an incorrect choice available.

Run this check from the repository root with Chromium and the Python
provider dependencies installed. Set `BOBBY_SELECTOR_PYTHON` to choose
an interpreter instead of `python3`. No model or adapter is required.

```sh
cargo test --locked -p runtime-tests --test selector_capture -- \
  verified_selector_policy verified_selector_ambiguity --ignored --nocapture --test-threads=1
```

Chromium verifies the original five pairs and six extra pairs for this
check alone. The `policy` JSON line lists blocked indices for all 22 pages.
The check enumerates all five choices per page. All 11 targets must stay
available and all 99 distractors must be blocked. The extra pairs stay
outside training and model comparisons.

The ambiguity check follows repeated links and buttons on two additional
pages. The caller knows the intended occurrence. Each initial follow must
stop before clicking. The caller adds the returned ordinal to the original
hints and verifies the destination on one retry. The check records the
tool sequence and fails if an extra accessibility snapshot was needed.
These duplicate labels exercise runtime recovery only. They provide no
unique label for training the text selector.

In a fitted comparison, `blocked_false_selections` counts wrong raw
choices stopped by policy and `blocked_correct_targets` counts correct
choices lost. A blocked choice still counts toward the original raw
metric. Only the model can earn credit for an explicit `-1`.

### Measure transfer to new layouts and wording

Run the separate holdout from the repository root. By default it checks
all candidate indices without loading a model.

```sh
cargo test --locked -p runtime-tests --test selector_capture verified_selector_holdout -- --ignored --nocapture
```

The fixture uses 16 disposable Chromium visits. Four tasks each have a
present and an absent version on two layouts. The static page has four
buttons. The refreshed page starts with the opposite answer, then replaces
the controls in reverse order with two links and two buttons. The fixture
checks both accessibility inventories and verifies each present target by
its own destination. It creates two ranked windows per final inventory,
one for a direct instruction and one for a paraphrase.

For an approved offline base comparison, run this command instead. It
requires the local MLX snapshot and makes exactly 32 calls. It never
fits or loads an adapter. Model answers cannot trigger browser actions.

```sh
HF_HUB_OFFLINE=1 BOBBY_SELECTOR_HOLDOUT=base \
  BOBBY_SELECTOR_PYTHON="$PYTHON" BOBBY_SELECTOR_MODEL="$SNAPSHOT" \
  cargo test --locked -p runtime-tests --test selector_capture verified_selector_holdout -- --ignored --nocapture
```

The `holdout` JSON line includes a digest of the verified windows and
labels. Each layout and wording group has four targets and 28 distractors.
`targets_retained` and `distractors_blocked` measure the rules across all
choices. For model runs, add `correct_targets` and `correct_absences` to
count correct raw answers out of eight per group. Subtract
`blocked_false_selections` from `false_selections` to count incorrect
proposals left available. Scores are measurements, so errors stay in the
report without failing the fixture.

These are paired observations of four tasks. Layout comparisons combine
role and ordering changes. Only the final controls reach the selector.
Keep the examples out of training and reserve fresh cases when tuning
against these results.

### Check cart variants and stale destinations

Run the two product suites separately from training. Include the browser
check on one changing link inventory to exercise stale target handling.

~~~sh
cargo test --locked -p runtime-tests --test selector_capture -- \
  verified_cart_holdout verified_accessory_holdout stale_follow_destination \
  --ignored --nocapture --test-threads=1
~~~

Each suite prints a `cart-holdout` line for four families, 32 windows and
16 visits. The two suites use different families and run without inference,
even when the base comparison is enabled. Both now cover regressions.
Report them separately. These counts describe which choices the rules
permit. They do not measure model accuracy. Once a case informs a rule,
use it for regression checks and reserve new families for the next evaluation.

Use the separate variant suite to measure transfer to four other families. It runs
16 more Chromium visits and never requests inference.

~~~sh
cargo test --locked -p runtime-tests --test selector_capture verified_variant_holdout -- --ignored --nocapture
~~~

The `variant-holdout` report uses the same four groups. In each group,
`targets_isolated` counts how often only the correct choice remains across
four present cases. `absences_fully_blocked` counts how often no choice
remains across four absent cases. Across all 16 pages, `wording_agreement`
counts identical sets of permitted controls under both wordings, ignoring
changes to ranking. Agreement alone can include two wrong answers.

The destination check removes a duplicate link and changes the remaining
link's address without changing its name. The old ordinal and address must
both fail before activation. Only the current address may receive a visit.
An assisted follow keeps available link and element identifiers local to
dispatch. A matching name alone cannot detect every change to a control
without stable identifiers. Keep the expected destination check in place.

## Review and reserve examples

Run the remaining commands from `scripts/vision-mlx`. Freeze one private
selector capture for one approved profile and origin. Use the trusted
`PROFILE_ID` and `SITE_ID` digests described below. Use fresh private
directories for each split. Keep captures, indexes and evidence outside Git.

```sh
umask 077
CAPTURE="$PRIVATE/selector/vision-corpus.jsonl"
python training/corpus_lint.py --summary --input "$CAPTURE"
python training/review_corpus.py --input "$CAPTURE" \
  --profile-id "$PROFILE_ID" --site-id "$SITE_ID" > "$PRIVATE/index.json"
```

Have the independent task verifier write one JSON object per reviewed
decision to `receipts.jsonl`. Omit unknown outcomes. Keep the original
observations for audit. The join checks consistency and evidence reuse.
It relies on the verifier for the truth of each observation. Never infer
a label from a click, timeout, score or model response alone.

| Receipt fields | Source |
| --- | --- |
| `captureSha256` | Index digest of the entire capture |
| `line`, `recordSha256`, `runId` | Matching entry in `decisions`. Lines start at 1. The record digest includes the final newline. |
| `evidenceSha256` | Unique lowercase SHA-256 of the independent observation for that decision |
| `journey` | Task group of up to 32 lowercase letters, digits or hyphens starting with a letter. Keep private identifiers out. |
| `labelEvidence` | Either `verifiedTarget` or `confirmedAbsent` |

For `verifiedTarget`, add `destinationCount` equal to 1 and the independently
verified zero-based `targetIndex`, `role` and `name` from the pre-action
window. The control must be unique and match the successful selection.
For `confirmedAbsent`, add only `windowInspected` equal to true and
`matchingControls` equal to 0 after inspecting the entire window. The
capture must show a failed or rejected decision without a target index.
Use UTF-8 JSONL with a final newline and at most 64 KiB per line.

```sh
python training/review_corpus.py --input "$CAPTURE" \
  --profile-id "$PROFILE_ID" --site-id "$SITE_ID" \
  --receipts "$PRIVATE/receipts.jsonl" --output "$PRIVATE/reviewed.jsonl" \
  > "$PRIVATE/review-summary.json"
```

The command refuses to replace existing data. Check the reported digests,
counts and unresolved decisions before splitting. A changed capture needs
a fresh index and another review. Reserve the journey `unseen` for new layouts.
In the lint summary, `layouts` counts ordered windows and `inventories`
counts the same role and name pairs regardless of order, including repeats.
Compare `eligible_overlap.inventories` across files to detect reordered
copies. Training and validation keep those copies together. An unseen
split rejects them. Label indices and shadow routing still use the original
order. If regrouping changes a previously pinned split, review a fresh
preflight before fitting.

Set `CUTOFF` to the UTC start of the later visits. Each run must fall wholly
on one side. Later visits may repeat known layouts. Keep them independent of
the unseen layouts.

```sh
python training/oos_split.py --input "$PRIVATE/reviewed.jsonl" \
  --later-since "$CUTOFF" --out-dir "$PRIVATE/time"
python training/oos_split.py --input "$PRIVATE/time/later_train.jsonl" \
  --holdout unseen --out-dir "$PRIVATE/layout"
python training/corpus_lint.py --input "$PRIVATE/layout/oos_train.jsonl"
```

## Check the training split

The input needs at least two independent run and layout groups. After the
split and deduplication, training must still contain a verified target and
a confirmed absence. Validation can contain just one class. Keep reserved
visits and unseen layouts out of this input.

MLX drops incomplete batches. Choose a batch size that divides both selected
counts exactly. For example, six training rows and four validation rows allow
batch sizes one and two. At size two, budget at least three iterations for
one pass over training. Site training and shadow evaluation reject settings
that cannot cover the selected training rows. Validation loss can still sample
the available batches according to `val_batches`.

Supply the trusted profile and origin
digests from the authorized runtime scope, never a page or model response.
Each digest is lowercase SHA-256 over the domain (`profile` or `origin`),
one zero byte and the UTF-8 identity. Use the durable profile ID and the
canonical origin including any non-default port.
All `selector/1` training requires both digests, `--schema v1` and a local
snapshot. Use the same model identifier and snapshot for comparison.

```sh
export HF_HUB_OFFLINE=1
python training/mlx_finetune.py --preflight --schema v1 --model "$MODEL" --snapshot "$SNAPSHOT" \
  --profile-id "$PROFILE_ID" --site-id "$SITE_ID" \
  --input "$PRIVATE/layout/oos_train.jsonl" --batch-size 1 --iters "$ITERS"
```

Check `train` and `validation` for the selected counts, `duplicates` for
removed repeats and `max_batch_size` for the largest common divisor.
Check `min_iters` for the requested `batch_size` against the approved budget.
Review the requested `iters` and split `seed`.
The command hashes the input and local snapshot without importing MLX,
loading the model or writing an adapter. A successful check confirms input
support only. It cannot establish model compatibility or a quality gain.
If training lacks either class, collect and review more independent examples.

In the MLX environment, use `--preflight-tokens` in place of `--preflight`
to check the actual chat template, prompt mask and answers. This loads the
local tokenizer and reports `longest_sequence` and `max_seq_length` without
loading model weights or fitting an adapter. If the limit would truncate a
row, the command reports the minimum required length. Review the memory
budget before increasing `--max-seq-length`. Site training runs the same
checks and reuses the tokenized batches in memory.

Save the reviewed `preflight_sha256` as `PREFLIGHT_SHA`. It covers the profile
and origin, exact corpus bytes, ordered split, prompt version, model identifier,
local snapshot contents and training settings. Moving the corpus or snapshot
with the same contents and model identifier preserves the digest. The output
directory is independent.

To recheck without training, repeat the command above with both `--preflight`
and `--preflight-sha256 "$PREFLIGHT_SHA"`. If the digest differs, review the
changed inputs before accepting a new digest.

## Train and compare offline

Proceed only if the runtime still needs assistance and the approved compute
budget permits training. Passing the reviewed digest makes training reject
changes before loading MLX or writing an adapter. Omitting it keeps the input
checks but skips comparison with the earlier run. Site training records the
computed digest in `metadata.json`.

Choose a fresh output directory outside the snapshot for each V1 run.
Training refuses an existing `mlx-lora-bobby-v1` destination. It keeps
checkpoints in a private staging directory and moves the final weights,
adapter configuration and metadata into place together after the snapshot
check.

```sh
python training/mlx_finetune.py --schema v1 --model "$MODEL" --snapshot "$SNAPSHOT" \
  --profile-id "$PROFILE_ID" --site-id "$SITE_ID" \
  --input "$PRIVATE/layout/oos_train.jsonl" --output "$PRIVATE/models" \
  --batch-size 1 --iters "$ITERS" --preflight-sha256 "$PREFLIGHT_SHA"
ADAPTER="$PRIVATE/models/mlx-lora-bobby-v1"
```

Set `ADAPTER_SHA` to the trainer's printed adapter SHA-256. This digest
covers the saved files. Keep it separate from the input `PREFLIGHT_SHA`.

```sh
python training/site_shadow.py --model "$MODEL" --snapshot "$SNAPSHOT" \
  --profile-id "$PROFILE_ID" --site-id "$SITE_ID" --max-calls "$MAX_CALLS" \
  --adapter "$ADAPTER" --adapter-sha256 "$ADAPTER_SHA" \
  --corpus "$PRIVATE/layout/oos_train.jsonl" --unseen "$PRIVATE/layout/oos_test.jsonl" \
  --later "$PRIVATE/time/later_test.jsonl" > "$PRIVATE/shadow.json"
```

Budget two calls per test row. Compare correct positives, wrong selections,
coverage, rejection, support and p95 latency. The report scores every raw
prediction. Only layouts selected for fitting can count toward
`eligible_actions`, and the controls must be unambiguous. This count includes
cases where the selector abstained on an eligible layout.

`fallback_reasons` counts the first reason for each fallback. A new or
validation-only layout counts as `untrained_layout`. On a trained layout,
the reasons are `ambiguous_layout`, `invalid_output`, `abstention` or
`conflicting_choice`. The counts sum to `fallbacks`. Both the training and
validation partitions still participate in checks for shared runs, timing
and unseen layouts. Shadow evaluation cannot click, submit, install weights
or change the serving model. A rollout requires separate approval.
