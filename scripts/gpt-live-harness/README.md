# GPT-Live measurement harness

Drives real GPT-Live sessions the way Ring's voice representative does, and measures what the model
does. Use it before changing the model or the representative's instructions. It is not a test suite
and no build includes it. Every run calls OpenAI's real API and costs money.

## Run it

You need macOS (its `say` makes the test speech), Rust 1.98 and an `OPENAI_API_KEY`, in the
environment or in `.env` at the top of the repository.

1. Add these lines to the end of `crates/ring-media/src/representative.rs`. Never commit them.

   ```rust
   #[cfg(test)]
   #[path = "../../../scripts/gpt-live-harness/harness.rs"]
   mod harness;
   ```

2. Run a scenario. The number is how many times to repeat it (3 if left out).

   ```bash
   RING_GPT_LIVE_MODEL=gpt-live-1.1 scripts/gpt-live-harness/run.sh opening 5
   ```

| Scenario | What it measures |
|---|---|
| `opening` | How soon the opening is heard, and whether it is said word for word |
| `delegation` | Delegating straight to the silicon: the hand-off, the progress update and the answer |
| `responses` | Delegating to the Responses backend with `ask_silicon` (`HARNESS_BACKEND` picks its model) |
| `transcribe` | Word error rate over five English accents and one Spanish clip (`HARNESS_NOISE=<peak>` adds noise) |
| `readback` | Natural Voice reading a greeting, a booking and a long voicemail |
| `probe` | What a raw session accepts, with and without standby (`HARNESS_MODELS=a,b` picks the models) |

One process measures one model, the one in `RING_GPT_LIVE_MODEL`. Results go to
`target/gpt-live-harness/`: `results.jsonl`, and what the model said in `out/`. `HARNESS_DIR` picks
another folder. If the build cannot download libwebrtc, point `LK_CUSTOM_WEBRTC` at an unpacked copy.

The people, orders and appointments in the scenarios are made up.

## Results, 24 November 2026: gpt-live-1 and gpt-live-1.1

Ring moved to `gpt-live-1.1` after this comparison. It has used `gpt-live-1.2` since 1.2.0, which is
not measured here.

| | gpt-live-1 | gpt-live-1.1 |
|---|---|---|
| Opening: first audible after `session.started` (5 runs) | 1.83–2.79 s, median 2.50 | 1.38–1.69 s, median **1.59** |
| Opening said exactly | 5/5, then silent | 5/5, then silent |
| Opening speech length (same 22 words) | 4.9–6.2 s | 5.6–7.4 s |
| Connect and `session.started` | median 1.02 s | median 0.96 s |
| Delegation created after the caller stops (3 runs) | 0.70–1.11 s | 0.68–0.89 s |
| "Let me check" audible after the caller stops | 1.42–1.73 s | 1.61–1.74 s |
| Progress update spoken after it is appended | 0.92–1.08 s, 3/3 | 0.94–1.13 s, 3/3 |
| Answer spoken after it is appended, with the facts | 0.79–1.22 s, 3/3 | 0.83–1.27 s, 3/3 |
| Word error rate, clean speech, 5 English accents × 3 | 1.7% | **1.0%** |
| Word error rate with noise (SNR about 7–11 dB) | 4.2% (8/15 clips wrong) | **2.5%** (4/15) |
| Spanish clip | exact | exact |
| Natural Voice readback (3 texts × 3) | 9/9 first attempt | 9/9 first attempt |
| Long voicemail (2 readback chunks), voiced time | 21.8–22.8 s | 24.4–29.1 s |
| Output silence | digital zeros | digital zeros |
| Longest gap between events | ≤ 685 ms | ≤ 711 ms |

- `gpt-live-1.1` speaks more slowly on longer passages: openings by 1–2 s, the long voicemail by up
  to about 30%.
- ring-media's timing constants held for both models: `OPENING_GRACE` (6 s), `SILENCE_LIMIT` (20 s),
  `SILENT` (64) and `READBACK_QUIET` (2 s; the longest pause inside a readback was 740 ms).
- Standby does not work over WebSocket, which ring-media used for every session then.
  `idle_timeout_s` is refused with "requires a standard WebRTC session with wake policy support", and
  `wake_policy` as an unknown parameter. It would not suit a representative anyway: a speech wake
  policy blocks the opening said while the call rings, and Natural Voice readback.
- The Responses backend's `code_interpreter` tool needs `"container": {"type": "auto"}`. Without it
  every delegation fails with `responses_validation_failed`.
