#!/bin/sh
# Print the Homebrew formula for a putio release.
#
#   formula.sh VERSION DIR
#
# VERSION is the tag without its leading v (0.6.0). DIR holds the release
# archives' .sha256 files, named putio-vVERSION-TARGET.tar.gz.sha256.
set -eu

version=$1
dir=$2
base="https://github.com/ukanga/putio/releases/download/v$version"

sha() {
    file="$dir/putio-v$version-$1.tar.gz.sha256"
    if [ ! -s "$file" ]; then
        echo "missing $file" >&2
        exit 1
    fi
    cut -d ' ' -f 1 "$file"
}

# Fails the whole script when a checksum is missing: $(...) alone would not.
for target in aarch64-apple-darwin x86_64-apple-darwin \
    aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu; do
    sha "$target" >/dev/null
done

archive() {
    printf '      url "%s/putio-v%s-%s.tar.gz"\n      sha256 "%s"\n' \
        "$base" "$version" "$1" "$(sha "$1")"
}

cat <<RUBY
# Written by putio's release workflow; changes here are overwritten.
class Putio < Formula
  desc "Download put.io folders to this computer, on a schedule"
  homepage "https://github.com/ukanga/putio"
  version "$version"
  license "MIT"

  on_macos do
    on_arm do
$(archive aarch64-apple-darwin)
    end
    on_intel do
$(archive x86_64-apple-darwin)
    end
  end

  on_linux do
    on_arm do
$(archive aarch64-unknown-linux-gnu)
    end
    on_intel do
$(archive x86_64-unknown-linux-gnu)
    end
  end

  depends_on "rclone"

  def install
    bin.install "putio"
  end

  def caveats
    <<~EOS
      To choose put.io folders to download, and download them every hour:
        putio setup
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/putio --version")
  end
end
RUBY
