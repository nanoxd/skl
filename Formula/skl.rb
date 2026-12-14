class Skl < Formula
  desc "Keep agent skills in sync across coding agents and machines"
  homepage "https://github.com/nanoxd/skl"
  license "MIT"

  depends_on "git"

  on_macos do
    on_arm do
      url "https://github.com/nanoxd/skl/releases/download/v0.4.1/skl-aarch64-apple-darwin.tar.gz"
      sha256 "5e665ab675ce3f6ab50a2082119751fbaffdab1eb197a234b0b8d5db43f11d59"
    end
    on_intel do
      url "https://github.com/nanoxd/skl/releases/download/v0.4.1/skl-x86_64-apple-darwin.tar.gz"
      sha256 "b4b8627b217f1430770ed241aa657cf7e21132ed9278392f20a86e385c7801d6"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/nanoxd/skl/releases/download/v0.4.1/skl-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "6bffce1996e6ff591404402c145410a95e4d3a37ae3c5865413e3705f1695a73"
    end
    on_intel do
      url "https://github.com/nanoxd/skl/releases/download/v0.4.1/skl-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "a62e445bda1c6971fc48e2574121c33a5541c425d5fa201f14af81ca1227e17b"
    end
  end

  def install
    bin.install "skl"
  end

  test do
    ENV["SKL_CONFIG_DIR"] = (testpath/"config").to_s
    ENV["SKL_DATA_DIR"] = (testpath/"data").to_s
    ENV.delete("SKL_PROFILE")
    (testpath/"local/SKILL.md").write("---\nname: local\n---\nA local test skill.\n")

    assert_match version.to_s, shell_output("#{bin}/skl --version")
    system bin/"skl", "add", testpath/"local", "--agent", (testpath/"skills").to_s
    assert_equal testpath/"local", (testpath/"skills/local").realpath
    system bin/"skl", "sync", "--locked"
    system bin/"skl", "remove", "local"
    refute_path_exists testpath/"skills/local"
    assert_path_exists testpath/"local/SKILL.md"
  end
end
