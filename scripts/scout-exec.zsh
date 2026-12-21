#!/usr/bin/env zsh
set -euo pipefail

if (( $# < 1 )); then
  echo "Usage: $0 \"Task description\"" >&2
  exit 1
fi

TASK="$*"
ROOT="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
cd "$ROOT"

# Locate scout.md locally or globally
SCOUT_PROMPT="${SCOUT_PROMPT:-$ROOT/prompts/scout.md}"
[[ -f "$SCOUT_PROMPT" ]] || SCOUT_PROMPT="$HOME/.config/code-map/scout.md"
if [[ ! -f "$SCOUT_PROMPT" ]]; then
  echo "Missing scout.md ($SCOUT_PROMPT)" >&2
  exit 1
fi

# Temporary files inside gitdir (also works with worktrees) so git status stays clean
GIT_DIR_PATH="$(git rev-parse --git-dir 2>/dev/null || true)"
if [[ -n "$GIT_DIR_PATH" && -d "$GIT_DIR_PATH" ]]; then
  PACK_FILE="$GIT_DIR_PATH/scout-pack.md"
  PROMPT_FILE="$GIT_DIR_PATH/scout-prompt.tmp"
else
  PACK_FILE="/tmp/code-map-scout-pack.md"
  PROMPT_FILE="/tmp/code-map-scout-prompt.tmp"
fi
trap 'rm -f "$PROMPT_FILE"' EXIT

# Configurable CLI tools (override via environment variables)
SCOUT_CMD="${SCOUT_CMD:-gemini -m gemini-2.5-flash -p -}"
EXEC_CMD="${EXEC_CMD:-gemini -m gemini-2.5-pro -p -}"

# 1. Snapshot working tree state before the Scout phase
STATUS_BEFORE="$(git status --porcelain 2>/dev/null || true)"

echo "→ [1/3] Running Scout phase..."
{
  cat "$SCOUT_PROMPT"
  printf "\n\n---\n## Task\n%s\n" "$TASK"
} > "$PROMPT_FILE"
eval "$SCOUT_CMD" < "$PROMPT_FILE" > "$PACK_FILE"

# 2. Automatic checks (read-only + non-empty output + budget + structure)
STATUS_AFTER="$(git status --porcelain 2>/dev/null || true)"
if [[ "$STATUS_BEFORE" != "$STATUS_AFTER" ]]; then
  echo "WARNING: Scout modified files in the repository! Check 'git status'." >&2
  exit 1
fi

CHARS="$(wc -c < "$PACK_FILE" | tr -d ' ')"
if (( CHARS == 0 )); then
  echo "ERROR: Scout returned an empty Context Pack ($PACK_FILE)." >&2
  exit 1
fi
TOKENS=$(( (CHARS + 3) / 4 ))

echo "→ [2/3] Context Pack saved: $PACK_FILE (~${TOKENS} tokens)"

if (( TOKENS > 3500 )); then
  echo "  ! Budget exceeded (target <= 3,500 tokens)."
fi
for section in "## 2. Target Slices" "## 5. Open Risks"; do
  grep -q "$section" "$PACK_FILE" || echo "  ! Missing section: $section"
done

# 3. Short human gate before handing off to the Executor
while true; do
  printf "\n[Enter] run Executor | [v] view/edit pack | [c] copy (pbcopy) | [q] abort: "
  read -r CHOICE
  case "$CHOICE" in
    q|Q)
      echo "Aborted. Pack saved at: $PACK_FILE"
      exit 0
      ;;
    c|C)
      if command -v pbcopy >/dev/null 2>&1; then
        pbcopy < "$PACK_FILE"
        echo "Copied to clipboard. Pack: $PACK_FILE"
        exit 0
      else
        echo "pbcopy is not available on this system. Pack: $PACK_FILE" >&2
      fi
      ;;
    v|V)
      "${EDITOR:-nano}" "$PACK_FILE"
      CHARS="$(wc -c < "$PACK_FILE" | tr -d ' ')"
      TOKENS=$(( (CHARS + 3) / 4 ))
      echo "→ Updated Context Pack (~${TOKENS} tokens): $PACK_FILE"
      ;;
    "")
      break
      ;;
    *)
      echo "Unknown option: $CHOICE"
      ;;
  esac
done

echo "→ [3/3] Handing Context Pack to Executor..."
{
  printf "Execute the following task using the verified Scout Context Pack below. Follow the Executor Mode rules in AGENTS.md.\n\n"
  printf "## Task\n%s\n\n" "$TASK"
  cat "$PACK_FILE"
} > "$PROMPT_FILE"
eval "$EXEC_CMD" < "$PROMPT_FILE"
