#!/bin/sh
# Publishes target/images/ to github.com/NikolajMosbaek/declutter-diff-assets, which the
# README shows its pictures from. Images stay out of this repository: every version of an
# image committed here would be downloaded by every clone, forever.
#
#   cargo run --example demo                      # the SVG screenshots
#   mkdir -p target/images && vhs docs/demo.tape  # the GIFs, if the demo changed
#   vhs docs/pr.tape
#   docs/publish-images.sh "Refresh the screenshots for the new layout"
#
# Run from the repository root.
set -eu

message=${1:-Refresh the README images}
assets=target/declutter-diff-assets

if [ ! -d target/images ] || [ -z "$(ls target/images)" ]; then
    echo "nothing in target/images: run cargo run --example demo first" >&2
    exit 1
fi

if [ -d "$assets/.git" ]; then
    git -C "$assets" pull --ff-only --quiet
else
    git clone --quiet https://github.com/NikolajMosbaek/declutter-diff-assets.git "$assets"
fi

cp target/images/* "$assets/"
git -C "$assets" add -A
if git -C "$assets" diff --cached --quiet; then
    echo "the published images are already up to date"
    exit 0
fi
git -C "$assets" diff --cached --stat
git -C "$assets" commit --quiet -m "$message"
git -C "$assets" push --quiet
echo "published; the README shows the new images within a few minutes"
