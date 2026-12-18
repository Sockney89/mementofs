class Mementofs < Formula
  desc "Local-only memory graph for AI coding agents, exposed over MCP"
  homepage "https://github.com/Sockney89/mementofs"
  version "0.11.0"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/Sockney89/mementofs/releases/download/v0.11.0/mementofs-v0.11.0-aarch64-apple-darwin.tar.gz"
      sha256 "be6430fbbe477e2cc597e7c9b5cbf1b54ab48ab38c29a05d3172aba735eb49e6"
    else
      url "https://github.com/Sockney89/mementofs/releases/download/v0.11.0/mementofs-v0.11.0-x86_64-apple-darwin.tar.gz"
      sha256 "ad2c522ac83a987a91d73f15e3928cf9627ccd3b98d8ec1bcb83d60b9f0afd5a"
    end
  end

  on_linux do
    url "https://github.com/Sockney89/mementofs/releases/download/v0.11.0/mementofs-v0.11.0-x86_64-unknown-linux-gnu.tar.gz"
    sha256 "edac8bbfbdd7144f90b9f3694e0c7b30bb97cc6de4ee4b9b9c8eb2df2eaacba9"
  end

  def install
    bin.install Dir["*/mementofs"].first
  end

  test do
    assert_match "mementofs", shell_output("#{bin}/mementofs --version")
  end
end
