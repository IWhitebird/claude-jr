# Homebrew formula for claude-jr: installs the released binary.
#
#   brew tap iwhitebird/claude-jr https://github.com/IWhitebird/claude-jr
#   brew install iwhitebird/claude-jr/claude-jr
#
# Written by scripts/formula.sh at each release; change that, not this.
class ClaudeJr < Formula
  desc "Small, fast coding agent for the terminal, in one binary"
  homepage "https://claudejr.iwhitebird.com"
  version "0.3.2"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/IWhitebird/claude-jr/releases/download/v0.3.2/claudejr-macos-aarch64"
      sha256 "6ab52b071a8c1ffb0ef55c52ef6a452577085c5968884c7939f598dc7a32fe41"
    end
    on_intel do
      url "https://github.com/IWhitebird/claude-jr/releases/download/v0.3.2/claudejr-macos-x86_64"
      sha256 "08c6068c718b09f53994625c2d5f73f69869ef5ba9d0fd06e73d6bb69ca7ab78"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/IWhitebird/claude-jr/releases/download/v0.3.2/claudejr-linux-aarch64"
      sha256 "739cb746e8e1976ab38dad88e8810014e4b6f9fc7ae2f24c49c57d49ce80ba2d"
    end
    on_intel do
      url "https://github.com/IWhitebird/claude-jr/releases/download/v0.3.2/claudejr-linux-x86_64"
      sha256 "8c4463ace7fc69c5382cfc0a7bd7eaeba7d6bc14daae96089e32595b21353204"
    end
  end

  def install
    bin.install Dir["claudejr-*"].first => "claudejr"
  end

  test do
    assert_equal "claude-jr #{version}", shell_output("#{bin}/claudejr --version").strip
  end
end
