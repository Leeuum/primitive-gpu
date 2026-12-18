#!/bin/bash
# check.sh - Run -check for every shape mode on both GPU paths and both scores, and say PASS or FAIL against check_baseline.tsv.
# Usage: ./check.sh          compare with the saved numbers
#        ./check.sh --save   save the numbers of the rows that ran as the new reference; other saved rows stay
# The run fails when a row has more mismatching candidates or more wrong batch winners than the saved row, or has no saved row.
# It also runs the GPU search (-search gpu; -check turns it off) for every mode and once with creative rules, and fails if a triangle, rectangle,
# ellipse, circle or rotated rectangle's expected score differs from the exact one, or a curve, rotated ellipse or
# polygon's differs by more than NEAR_MAX (relative), or if the end-of-run self-check (running score against a full recompute) fails.
set -euo pipefail
cd "$(dirname "$0")"
BIN=${BIN:-target/release/primitive-gpu}
N=${N:-10}
MODES=${MODES:-"1 2 3 4 5 6 7 8"}
RASTERS=${RASTERS:-"gpu cpu"}
METRICS=${METRICS:-"squared plain"}
PIC=${PIC:-owl}
BASE=check_baseline.tsv
new=$(mktemp)
merged=$(mktemp)
trap 'rm -f "$new" "$merged"' EXIT
printf "metric\traster\tmode\tcandidates\tdiffer\tmax_diff\twinner_differs\tscore\n" >"$new"
for e in $METRICS; do
for r in $RASTERS; do
  for m in $MODES; do
    out=$("$BIN" -i "../examples/$PIC.png" -o /tmp/check_out.png -n "$N" -m "$m" -seed 1 -j 8 -k 32 -v -check -raster "$r" -metric "$e" 2>&1)
    cand=$(sed -n 's/^check: \([0-9]*\) candidates.*/\1/p' <<<"$out")
    differ=$(sed -n 's/^  score differs from exact: \([0-9]*\) candidates.*/\1/p' <<<"$out")
    maxd=$(sed -n 's/.*max |diff| \([0-9]*\),.*/\1/p' <<<"$out")
    win=$(sed -n 's/^  batch winner differs: \([0-9]*\) of.*/\1/p' <<<"$out")
    score=$(grep "^$N: " <<<"$out" | sed 's/.*score=\([0-9.]*\).*/\1/')
    printf "%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n" "$e" "$r" "$m" "$cand" "$differ" "$maxd" "$win" "$score" >>"$new"
  done
done
done
if [ "${1:-}" = "--save" ]; then
  [ -f "$BASE" ] || head -n 1 "$new" >"$BASE"
  # Replace the rows that ran, keep the other saved rows, and add new rows at the end.
  awk -F'\t' 'NR==FNR { if (FNR>1) { k=$1 FS $2 FS $3; row[k]=$0; order[++n]=k }; next }
    FNR==1 { print; next }
    { k=$1 FS $2 FS $3; if (k in row) { print row[k]; done[k]=1 } else print }
    END { for (i=1; i<=n; i++) if (!(order[i] in done)) print row[order[i]] }' "$new" "$BASE" >"$merged"
  cat "$merged" >"$BASE"
  column -t "$BASE"
  echo "Saved to $BASE"
  exit 0
fi
column -t "$new"
[ -f "$BASE" ] || { echo "FAIL: no $BASE. Run ./check.sh --save first."; exit 1; }
bad=$(awk -F'\t' 'NR==FNR { k=$1 FS $2 FS $3; d[k]=$5; w[k]=$7; next }
  FNR>1 { k=$1 FS $2 FS $3
    if (!(k in d)) { printf "  metric=%s raster=%s mode=%s: no saved row\n", $1, $2, $3; next }
    if ($5=="" || $7=="" || $5+0 > d[k]+0 || $7+0 > w[k]+0)
      printf "  metric=%s raster=%s mode=%s: differ %s (saved %s), wrong winners %s (saved %s)\n", $1, $2, $3, $5, d[k], $7, w[k] }' "$BASE" "$new")
# The GPU search: for kinds 1 to 5 every shape's expected error change must
# equal the exact one. Kinds 6 to 8 are drawn only close to exact on the GPU,
# so for them the largest relative difference must stay under NEAR_MAX.
SEARCH_MODES=${SEARCH_MODES:-"0 1 2 3 4 5 6 7 8"}
SEARCH_N=${SEARCH_N:-200}
NEAR_MAX=${NEAR_MAX:-0.25}
# Creative rules (search.wgsl random_with / mutate_with): mode 0 with an angle
# step, a size limit, a ratio limit and a grid.
SEARCH_RULES=${SEARCH_RULES:-"-angle-step 30 -max-size 25 -max-ratio 3 -grid 40"}
for e in $METRICS; do
  for m in $SEARCH_MODES rules; do
    if [ "$m" = rules ]; then set -- -m 0 $SEARCH_RULES; else set -- -m "$m"; fi
    out=$("$BIN" -i "../examples/$PIC.png" -o /tmp/check_out.png -n "$SEARCH_N" "$@" -seed 1 -v -search gpu -metric "$e" 2>&1)
    lines=$(grep "^gpu search: " <<<"$out" || true)
    echo "search metric=$e mode=$m: ${lines:-no gpu search line}" | paste -sd ' '
    exact=$(sed -n 's/^gpu search: \([0-9]*\) shapes, \([0-9]*\) differ.*/\1 \2/p' <<<"$lines")
    near=$(sed -n 's/^gpu search: \([0-9]*\) curve.*exact \([0-9.]*\)$/\1 \2/p' <<<"$lines")
    total=$(( ${exact%% *}+0 + ${near%% *}+0 ))
    if [ -z "$lines" ] || [ "$total" -ne "$SEARCH_N" ] \
      || { [ -n "$exact" ] && [ "${exact##* }" -ne 0 ]; } \
      || { [ -n "$near" ] && awk -v r="${near##* }" -v m="$NEAR_MAX" 'BEGIN { exit !(r > m) }'; }; then
      bad="$bad
  search metric=$e mode=$m: ${lines:-the GPU search did not run}"
    fi
    if grep -q "^WARNING: self-check failed" <<<"$out"; then
      bad="$bad
  search metric=$e mode=$m: $(grep "^WARNING: self-check failed" <<<"$out")"
    fi
  done
done
if [ -n "$bad" ]; then
  echo "FAIL: worse than $BASE"
  echo "$bad"
  exit 1
fi
echo "PASS"
