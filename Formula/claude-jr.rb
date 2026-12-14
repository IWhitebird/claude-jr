# Homebrew formula for claude-jr: installs the released binary.
#
#   brew tap iwhitebird/claude-jr https://github.com/IWhitebird/claude-jr
#   brew install iwhitebird/claude-jr/claude-jr
#
# Written by scripts/formula.sh at each release; change that, not this.
class ClaudeJr < Formula
  desc "Small, fast coding agent for the terminal, in one binary"
  homepage "https://claudejr.iwhitebird.com"
  version "0.3.3"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/IWhitebird/claude-jr/releases/download/v0.3.3/claudejr-macos-aarch64"
      sha256 "7826f3a64f2cac6ad0686a892c080921d6e11bb8f86694d05e6834c9cd6d341b"
    end
    on_intel do
      url "https://github.com/IWhitebird/claude-jr/releases/download/v0.3.3/claudejr-macos-x86_64"
      sha256 "d12882deb31b9a82736c78d468345db3c07ddc70629cd85dbe6ee6bd613b26bf"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/IWhitebird/claude-jr/releases/download/v0.3.3/claudejr-linux-aarch64"
      sha256 "c8be24bffe3d6f02c3f53a8fcfd7499e868ea87411296651ba3f85bcff8d3d20"
    end
    on_intel do
      url "https://github.com/IWhitebird/claude-jr/releases/download/v0.3.3/claudejr-linux-x86_64"
      sha256 "1e4af799ae0d00851097c61410a6638d16000b475b54d54a0e6ae3085eaf04a5"
    end
  end

  def install
    bin.install Dir["claudejr-*"].first => "claudejr"
  end

  test do
    assert_equal "claude-jr #{version}", shell_output("#{bin}/claudejr --version").strip
  end
end
