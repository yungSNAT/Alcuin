# Installs a release's prebuilt binaries. After each release, set the version and the 3 checksums
# from the release's .sha256 files.
class Alcuin < Formula
  desc "Source-backed consultations with durable sessions and guarded browser recovery"
  homepage "https://github.com/yungSNAT/Alcuin"
  version "0.2.0"
  license all_of: ["Apache-2.0", "MIT"]

  on_macos do
    depends_on arch: :arm64

    url "https://github.com/yungSNAT/Alcuin/releases/download/v#{version}/alcuin-aarch64-apple-darwin.tar.gz"
    sha256 "96ef4026d8577b054165738706429dd6e68a9e7a9e63b781883577ac9f2733c9"
  end

  on_linux do
    on_arm do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v#{version}/alcuin-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "f2175762d046fe87027a99bdb7d404d090041578fdc2d5ffe72b87331a4db305"
    end
    on_intel do
      url "https://github.com/yungSNAT/Alcuin/releases/download/v#{version}/alcuin-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "78be4b54c5eb4eb3816eff4f89dbd05e5f13df7c353cce0594497571c172151f"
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
