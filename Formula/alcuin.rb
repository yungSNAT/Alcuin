# Installs a release's prebuilt binaries. After each release, set the version in the 3 URLs
# and their checksums from the release's .sha256 files.
class Alcuin < Formula
  desc "Source-backed consultations with durable sessions and guarded browser recovery"
  homepage "https://github.com/yungSNAT/Alcuin"
  license all_of: ["Apache-2.0", "MIT"]

  on_macos do
    depends_on arch: :arm64

    on_arm do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v0.3.3/alcuin-aarch64-apple-darwin.tar.gz"
      sha256 "d713d2f5a8b2e7efc91cfc221c106c58610407dbca71c297f6a9c323b6876b32"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v0.3.3/alcuin-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "c05d3c6b6fd2c42dcde8dcd4422af6040e1cd3808253ef1e7b63a80da6057cc5"
    end
    on_intel do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v0.3.3/alcuin-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "255e10933a182e245ceb9478b9476336eba42d4b5175d387beab5f90fc07da9a"
    end
  end

  def install
    bin.install "alcuin", "alcuin-mcp"
  end

  test do
    assert_equal version.to_s, shell_output("#{bin}/alcuin --version").strip
    assert_path_exists bin/"alcuin-mcp"
  end
end
