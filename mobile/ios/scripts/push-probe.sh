#!/usr/bin/env bash
# Runs the phone apps' test (mobile/ios/scripts/probe.yml) on GitHub's macOS
# and Linux runners, for a Mac without Xcode: pushes a history-free snapshot
# of what the phone apps are built from (mobile/, crates/, shared/, LICENSE
# at HEAD) to the public repo feynnon/sokki-phone-probe, branch ios-port,
# with probe.yml as its only workflow. Public, because GitHub's runners are
# free there; the code goes public with the next release anyway. Never
# meetings' history: the commit has no parent. Robin agreed to the probe
# pushes and the TestFlight build from there (2027-01-02, "mach das").
#
#   mobile/ios/scripts/push-probe.sh <speech.wav>
#   mobile/ios/scripts/push-probe.sh --testflight
#
# --testflight pushes to branch testflight with scripts/testflight.yml as the
# workflow instead: it signs the app and uploads it to TestFlight.
#
# speech.wav: 16 kHz mono 16-bit with a plain 44-byte header, made-up text
# with the words "meeting", "garden", "kitchen" (never in the repo).
set -euo pipefail
wav="${1:?usage: push-probe.sh <speech.wav> | --testflight}"
flow=mobile/ios/scripts/probe.yml branch=ios-port
if [[ $wav == --testflight ]]; then
  flow=mobile/ios/scripts/testflight.yml branch=testflight wav=
fi
cd "$(git rev-parse --show-toplevel)"
idx=$(mktemp)
trap 'rm -f "$idx"' EXIT
export GIT_INDEX_FILE=$idx
git read-tree --empty
for p in mobile crates shared LICENSE; do
  git ls-tree -r HEAD -- "$p" | git update-index --index-info
done
blob=$(git hash-object -w "$flow")
git update-index --add --cacheinfo 100644,"$blob",.github/workflows/phones.yml
if [[ -n $wav ]]; then
  blob=$(git hash-object -w "$wav")
  git update-index --add --cacheinfo 100644,"$blob",probe-audio/dictation.wav
fi
tree=$(git write-tree)
unset GIT_INDEX_FILE
commit=$(git -c user.email=18052826+feynnon@users.noreply.github.com commit-tree "$tree" -m "$branch snapshot of $(git rev-parse --short HEAD)")
git push -q https://github.com/feynnon/sokki-phone-probe.git "$commit:refs/heads/$branch" --force
echo "pushed $commit; watch: gh run list -R feynnon/sokki-phone-probe -b $branch -L 1"
