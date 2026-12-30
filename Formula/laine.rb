class Laine < Formula
  desc "Cross-repository API change impact analyzer"
  homepage "https://github.com/javierhr1/laine"
  url "https://github.com/javierhr1/laine/releases/download/v0.3.0/laine-v0.3.0-aarch64-apple-darwin.tar.gz"
  sha256 "b5b5f908c97bb164a3e81595edd1a73a987107dae523c21f5e24c96ac9f42c72"
  license "MIT"

  on_macos do
    depends_on arch: :arm64
  end

  on_linux do
    depends_on arch: :x86_64

    on_intel do
      url "https://github.com/javierhr1/laine/releases/download/v0.3.0/laine-v0.3.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "63896e9942f620ef4412ad618d43b47a268c2c5c13d932a226fd20d95aa60da6"
    end
  end

  def install
    bin.install "laine"
    pkgshare.install "THIRD-PARTY-LICENSES"
  end

  test do
    assert_equal "laine #{version}", shell_output("#{bin}/laine --version").strip
  end
end
