#!/usr/bin/env bash
# Measures GPT-Live on the real API, the way Ring's representative uses it. It costs money.
#
#   scripts/gpt-live-harness/run.sh <scenario> [runs]
#
# Scenarios: opening, delegation, responses, transcribe, readback, probe. README.md here says what
# each one measures, and which line to add to representative.rs first. The key is read from
# OPENAI_API_KEY, or from .env at the top of the repository, and is never printed.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$root"

scenario=${1:-}
[ -n "$scenario" ] || { echo "usage: $0 <scenario> [runs]" >&2; exit 2; }

grep -q 'gpt-live-harness/harness.rs' crates/ring-media/src/representative.rs || {
  echo "add the harness module to representative.rs first (scripts/gpt-live-harness/README.md)" >&2
  exit 2
}

if [ -z "${OPENAI_API_KEY:-}" ] && [ -f .env ]; then
  set -a
  # shellcheck disable=SC1091
  . ./.env
  set +a
fi
[ -n "${OPENAI_API_KEY:-}" ] || { echo "OPENAI_API_KEY is not set" >&2; exit 2; }

export HARNESS_DIR=${HARNESS_DIR:-$root/target/gpt-live-harness}
export HARNESS_SCENARIO=$scenario HARNESS_RUNS=${2:-3}
mkdir -p "$HARNESS_DIR/speech" "$HARNESS_DIR/out"

# Makes a test clip (24 kHz, 16-bit, mono, no header) with a macOS voice, unless it is there.
clip() {
  local name=$1 voice=$2 text=$3 file
  file=$HARNESS_DIR/speech/$name
  [ -s "$file.pcm" ] && return
  command -v say >/dev/null || { echo "making $name.pcm needs macOS's say" >&2; exit 2; }
  say -v "$voice" -o "$file.wav" --file-format=WAVE --data-format=LEI16@24000 "$text"
  python3 -I -c 'import sys, wave
with wave.open(sys.argv[1]) as clip, open(sys.argv[2], "wb") as out:
    out.write(clip.readframes(clip.getnframes()))' "$file.wav" "$file.pcm"
  rm "$file.wav"
}

# The same words as in harness.rs, which compares what GPT-Live heard with them. `say` takes about
# as long as the speech, so each voice makes its clips beside the others.
jobs=()
{
  clip ask Samantha 'Hi, could you check whether my order for the blue standing desk has shipped yet?'
  clip es Mónica 'Hola, ¿me puedes decir a qué hora sale el tren para Valencia mañana por la mañana?'
} &
jobs+=($!)
for voice in Samantha Daniel Rishi Karen Moira; do
  {
    name=$(printf '%s' "$voice" | tr '[:upper:]' '[:lower:]')
    clip "t1-$name" "$voice" "I'd like to move my appointment with Doctor Patel from Tuesday morning to Thursday afternoon, if that still works for you."
    clip "t2-$name" "$voice" 'The meeting with Anika and Joaquin got pushed back, so please send the slides to Marguerite before lunch.'
    clip "t3-$name" "$voice" 'Can you remind me which hotel we stayed at in Lisbon last spring? I think it was near the river.'
  } &
  jobs+=($!)
done
for job in "${jobs[@]}"; do wait "$job"; done

cargo test -q -p silicon-ring-media harness -- --ignored --nocapture 2>&1 |
  grep -E '^(RESULT|FAILURE)|panicked|test result|error' |
  sed 's/sk-[A-Za-z0-9_-]*/sk-REDACTED/g'
