cask "clipboardx@beta" do
  arch arm: "aarch64", intel: "x86_64"

  version "0.8.11-beta.4"
  sha256 arm:   "fce8852233f1343deed393c3aa4333e31e5d3547924389f43c1791e99c2a4dd8",
         intel: "7959dc16f7b73e2f0f201470934a7d380b94ae73c8a2a0f1943f2f89eb01a65a"

  url "https://github.com/GXSZone/ClipboardX/releases/download/v#{version}/clipboardx-macos-#{arch}.zip"
  name "ClipboardX"
  desc "Offline clipboard manager and account vault"
  homepage "https://clipboardx.pages.dev/"

  livecheck do
    url :url
    regex(/^v?(\d+(?:\.\d+)+-beta\.\d+)$/i)
    strategy :github_releases do |json, regex|
      json.filter_map do |release|
        next if release["draft"] || !release["prerelease"]

        release["tag_name"]&.[](regex, 1)
      end
    end
  end

  auto_updates true
  conflicts_with cask: "clipboardx"
  depends_on macos: :ventura

  app "ClipboardX.app"

  uninstall quit: "dev.clipboardx.app"

  zap launchctl: "ClipboardX",
      trash:     [
        "~/Library/Application Support/ClipboardX",
        "~/Library/Caches/dev.clipboardx.app",
        "~/Library/Preferences/dev.clipboardx.app.plist",
        "~/Library/Saved Application State/dev.clipboardx.app.savedState",
      ]
end
