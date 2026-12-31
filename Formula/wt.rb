class Wt < Formula
  desc "Provision isolated Git worktrees on macOS"
  homepage "https://github.com/MacHatter1/wt"
  url "https://github.com/MacHatter1/wt.git", tag: "v0.3.0"
  license "MIT"

  depends_on "rust" => :build
  depends_on :macos

  def fetch
    system "cargo", "fetch", *std_cargo_fetch_args
  end

  def install
    system "cargo", "install", *std_cargo_args(path: "crates/wt-cli")
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/wt --version")
  end
end
