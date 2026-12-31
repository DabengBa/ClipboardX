cask "clipboardx" do
  arch arm: "aarch64", intel: "x86_64"

  version "0.8.26"
  sha256 arm:   "ca8ff6f449f5268756a76157ed8d99598a92de2e9d18a12b595576fb84fbeb6c",
         intel: "250b4f77776f008bf7b11144f80eac0ad6aa0fbddb0c00c75a66c64cd50c0615"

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
