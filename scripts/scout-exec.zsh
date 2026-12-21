#!/usr/bin/env zsh
set -euo pipefail

if (( $# < 1 )); then
  echo "Upotreba: $0 \"Opis zadatka\"" >&2
  exit 1
fi

TASK="$*"
ROOT="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
cd "$ROOT"

# Pronađi scout.md lokalno ili globalno
SCOUT_PROMPT="${SCOUT_PROMPT:-$ROOT/prompts/scout.md}"
[[ -f "$SCOUT_PROMPT" ]] || SCOUT_PROMPT="$HOME/.config/code-map/scout.md"
if [[ ! -f "$SCOUT_PROMPT" ]]; then
  echo "Nedostaje scout.md ($SCOUT_PROMPT)" >&2
  exit 1
fi

# Privremeni fajlovi unutar gitdir-a (radi i za worktree) da nikada ne prljaju git status
GIT_DIR_PATH="$(git rev-parse --git-dir 2>/dev/null || true)"
if [[ -n "$GIT_DIR_PATH" && -d "$GIT_DIR_PATH" ]]; then
  PACK_FILE="$GIT_DIR_PATH/scout-pack.md"
  PROMPT_FILE="$GIT_DIR_PATH/scout-prompt.tmp"
else
  PACK_FILE="/tmp/code-map-scout-pack.md"
  PROMPT_FILE="/tmp/code-map-scout-prompt.tmp"
fi
trap 'rm -f "$PROMPT_FILE"' EXIT

# Konfigurabilni CLI alati (prilagodi po želji kroz env promenljive)
SCOUT_CMD="${SCOUT_CMD:-gemini -m gemini-2.5-flash -p -}"
EXEC_CMD="${EXEC_CMD:-gemini -m gemini-2.5-pro -p -}"

# 1. Sačuvaj stanje radnog direktorijuma pre Scout faze
STATUS_BEFORE="$(git status --porcelain 2>/dev/null || true)"

echo "→ [1/3] Pokrećem Scout fazu..."
{
  cat "$SCOUT_PROMPT"
  printf "\n\n---\n## Task\n%s\n" "$TASK"
} > "$PROMPT_FILE"
eval "$SCOUT_CMD" < "$PROMPT_FILE" > "$PACK_FILE"

# 2. Automatska provera (read-only + ne-prazan izlaz + budžet + struktura)
STATUS_AFTER="$(git status --porcelain 2>/dev/null || true)"
if [[ "$STATUS_BEFORE" != "$STATUS_AFTER" ]]; then
  echo "UPOZORENJE: Scout je izmenio fajlove u repozitorijumu! Proveri 'git status'." >&2
  exit 1
fi

CHARS="$(wc -c < "$PACK_FILE" | tr -d ' ')"
if (( CHARS == 0 )); then
  echo "GREŠKA: Scout je vratio prazan Context Pack ($PACK_FILE)." >&2
  exit 1
fi
TOKENS=$(( (CHARS + 3) / 4 ))

echo "→ [2/3] Context Pack snimljen: $PACK_FILE (~${TOKENS} tokena)"

if (( TOKENS > 3500 )); then
  echo "  ! Prekoračen budžet (cilj do 3.500 tokena)."
fi
for section in "## 2. Target Slices" "## 5. Open Risks"; do
  grep -q "$section" "$PACK_FILE" || echo "  ! Nedostaje sekcija: $section"
done

# 3. Kratka ljudska kapija pre pokretanja Executora
while true; do
  printf "\n[Enter] pokreni Executor | [v] pregledaj/uredi paket | [c] kopiraj (pbcopy) | [q] prekini: "
  read -r CHOICE
  case "$CHOICE" in
    q|Q)
      echo "Prekinuto. Paket ostaje sačuvan u: $PACK_FILE"
      exit 0
      ;;
    c|C)
      if command -v pbcopy >/dev/null 2>&1; then
        pbcopy < "$PACK_FILE"
        echo "Kopirano u clipboard. Paket: $PACK_FILE"
        exit 0
      else
        echo "pbcopy nije dostupan na ovom sistemu. Paket: $PACK_FILE" >&2
      fi
      ;;
    v|V)
      "${EDITOR:-nano}" "$PACK_FILE"
      CHARS="$(wc -c < "$PACK_FILE" | tr -d ' ')"
      TOKENS=$(( (CHARS + 3) / 4 ))
      echo "→ Ažuriran Context Pack (~${TOKENS} tokena): $PACK_FILE"
      ;;
    "")
      break
      ;;
    *)
      echo "Nepoznata opcija: $CHOICE"
      ;;
  esac
done

echo "→ [3/3] Prosleđujem Context Pack Executoru..."
{
  printf "Execute the following task using the verified Scout Context Pack below. Follow the Executor Mode rules in AGENTS.md.\n\n"
  printf "## Task\n%s\n\n" "$TASK"
  cat "$PACK_FILE"
} > "$PROMPT_FILE"
eval "$EXEC_CMD" < "$PROMPT_FILE"
