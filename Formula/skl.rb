class Skl < Formula
  desc "Keep agent skills in sync across coding agents and machines"
  homepage "https://github.com/nanoxd/skl"
  license "MIT"

  depends_on "git"

  on_macos do
    on_arm do
      url "https://github.com/nanoxd/skl/releases/download/v0.5.0/skl-aarch64-apple-darwin.tar.gz"
      sha256 "b7bbcda69d1a5760634821828302840f0b43cdd711b30360fdea0eb0d255239b"
    end
    on_intel do
      url "https://github.com/nanoxd/skl/releases/download/v0.5.0/skl-x86_64-apple-darwin.tar.gz"
      sha256 "6ab99f43b52130884ba7147e49375108780a1f0f84c09f1fb560ef1145495b66"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/nanoxd/skl/releases/download/v0.5.0/skl-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "e0f22917417b57a0d92d6a14c05557e5ab4c14ce9b334e17e367ed9ea9b09110"
    end
    on_intel do
      url "https://github.com/nanoxd/skl/releases/download/v0.5.0/skl-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "fac93ba71fb486148eeb6af6167aeb4ec358a31e21079ff17e646e8b080a13de"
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
