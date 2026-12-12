# Installs a release's prebuilt binaries. After each release, set the version in the 3 URLs
# and their checksums from the release's .sha256 files.
class Alcuin < Formula
  desc "Source-backed consultations with durable sessions and guarded browser recovery"
  homepage "https://github.com/yungSNAT/Alcuin"
  license all_of: ["Apache-2.0", "MIT"]

  on_macos do
    depends_on arch: :arm64

    on_arm do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v0.3.1/alcuin-aarch64-apple-darwin.tar.gz"
      sha256 "17eb3813868958ce0a7d290fb259a8e0c22f4eb215337bcf36b3cf028d743701"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v0.3.1/alcuin-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "68b0a46c51b30babe1181bd2e36273885b2492f8730f942185f28ae91e171c28"
    end
    on_intel do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v0.3.1/alcuin-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "de0bebc642023cc487c06f28aaaebbeead8428a88a2d34200d32dde15ff34632"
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
