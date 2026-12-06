# Installs a release's prebuilt binaries. After each release, set the version in the 3 URLs
# and their checksums from the release's .sha256 files.
class Alcuin < Formula
  desc "Source-backed consultations with durable sessions and guarded browser recovery"
  homepage "https://github.com/yungSNAT/Alcuin"
  license all_of: ["Apache-2.0", "MIT"]

  on_macos do
    depends_on arch: :arm64

    on_arm do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v0.3.0/alcuin-aarch64-apple-darwin.tar.gz"
      sha256 "1950c18a5a439b6d75118d38567f52754039eb16b0d0765b3abba1f5d295d43a"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v0.3.0/alcuin-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "23142296b5966dc4f3325b667350c3c84f3c513e5a80d2997de27820600d9bff"
    end
    on_intel do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v0.3.0/alcuin-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "d95521daebdeba57379173f1c23d7d132a4ccd96e24e0ea1a6deec9720743390"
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
