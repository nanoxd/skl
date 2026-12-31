class Skl < Formula
  desc "Keep agent skills in sync across coding agents and machines"
  homepage "https://github.com/nanoxd/skl"
  license "MIT"

  depends_on "git"

  on_macos do
    on_arm do
      url "https://github.com/nanoxd/skl/releases/download/v0.5.1/skl-aarch64-apple-darwin.tar.gz"
      sha256 "177f37420fc2442c919bb2e6ce9ca227d63a7585bd20e590b4d9c0c0b467f209"
    end
    on_intel do
      url "https://github.com/nanoxd/skl/releases/download/v0.5.1/skl-x86_64-apple-darwin.tar.gz"
      sha256 "a70db4dac671a5ee98e1f803c08c5d0274bd94a6198f2fde8a580ccab986633c"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/nanoxd/skl/releases/download/v0.5.1/skl-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "cf59e0e413e500cec103c6bbc826035691a3079f3e7a6d2445aae188cbfa13fd"
    end
    on_intel do
      url "https://github.com/nanoxd/skl/releases/download/v0.5.1/skl-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "47ac24ab51b1f9a8ec9bb78452c5b03b55f71cfbecdbfbf3b8106c6bf0b0e529"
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
