class Josh < Formula
  desc "Git projections & sync tooling for monorepos"
  homepage "https://github.com/josh-project/josh"
  version "26.12.04"
  license "MIT"

  # Prebuilt darwin binary attached to the GitHub release by rust-macos.yml.
  # Formula updates are manual: bump the `version` line and the checksum; the
  # url interpolates from `version`.
  if OS.mac? && Hardware::CPU.arm?
    url "https://github.com/josh-project/josh/releases/download/r#{version}/josh-#{version}-aarch64-apple-darwin",
        using: :nounzip
    sha256 "60c18d667f886509b7897186b98d49d0b445cd540798e95c58ba053215f610c0"
  end

  livecheck do
    url :stable
    strategy :github_latest
    regex(/^r(\d+(?:\.\d+)+)$/i)
  end

  def install
    # The release asset is the bare binary; rename it into place.
    bin.install "josh-#{version}-aarch64-apple-darwin" => "josh"
  end

  test do
    system bin/"josh", "--version"
  end
end
