cask "clipboardx" do
  arch arm: "aarch64", intel: "x86_64"

  version "0.8.10"
  sha256 arm:   "b53793cae60087dd3bfe4137528569e8a9e952986a1d72ba8eb7a4331eb822a0",
         intel: "0e440106c091c0c7f9589e104c3f97cf55e80e6cbbb0955c5fb2034e3d54b81b"

  url "https://github.com/GXSZone/ClipboardX/releases/download/v#{version}/clipboardx-macos-#{arch}.zip"
  name "ClipboardX"
  desc "Offline clipboard manager and account vault"
  homepage "https://clipboardx.pages.dev/"

  livecheck do
    url :url
    strategy :github_latest
  end

  auto_updates true
  conflicts_with cask: "clipboardx@beta"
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
