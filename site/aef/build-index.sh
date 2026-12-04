#!/usr/bin/env bash
# Rebuild the per-zone index of AlphaEarth annual embedding files.
#
# The publisher's own index, aef_index.gpkg on Source Cooperative, is 540 MB,
# too large for a browser. This keeps only the year, the path and the UTM
# bounds of each file and writes one CSV per UTM zone, such as 10N.csv, so
# the app downloads only the zone a boundary falls in.
#
# Needs GDAL's ogr2ogr. Run from anywhere:  bash site/aef/build-index.sh
# Source: https://source.coop/tge-labs/aef, CC-BY 4.0.

set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
all="$(mktemp --suffix=.csv)"
trap 'rm -f "$all"' EXIT

ogr2ogr -f CSV "$all" \
  "/vsicurl/https://data.source.coop/tge-labs/aef/v1/annual/aef_index.gpkg" \
  -sql "SELECT path, year, utm_zone, utm_west, utm_south, utm_east, utm_north FROM aef_index_updated"

rm -f "${here:?}"/[0-9]*[NS].csv
# Columns in: path, year, utm_zone, west, south, east, north.
# Columns out: year, path below .../v1/annual/, west, south, east, north.
awk -F, -v dir="$here" 'NR > 1 && $1 ~ /\.tiff"?$/ {
  gsub(/"/, "")
  sub(/^.*\/v1\/annual\//, "", $1)
  file = dir "/" $3 ".csv"
  if (!(file in seen)) { print "year,path,west,south,east,north" > file; seen[file] = 1 }
  printf "%s,%s,%s,%s,%s,%s\n", $2, $1, $4, $5, $6, $7 > file
}' "$all"

ls "$here"/[0-9]*[NS].csv | wc -l | xargs echo "zone files written:"
