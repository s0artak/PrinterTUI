#!/bin/sh
# Writes the AUR, Homebrew and winget files for a release from its .sha256 assets:
#   sh packaging/update.sh 0.6.0
set -eu
v=$1
base="https://github.com/s0artak/PrinterTUI/releases/download/v$v"
cd "$(dirname "$0")"
sum() { curl -fsSL "$base/$1.sha256" | cut -d' ' -f1; }
lx=$(sum printertui-linux-x86_64) la=$(sum printertui-linux-aarch64)
mx=$(sum printegui-macos-x86_64) ma=$(sum printegui-macos-aarch64)
wx=$(sum printegui-windows-x86_64.exe) wa=$(sum printegui-windows-aarch64.exe)
desc="Print and scan: driverless printers, manual double-sided, eSCL and SANE scanning"

mkdir -p aur
cat > aur/PKGBUILD <<EOF
# Maintainer: s0artak <https://github.com/s0artak>
pkgname=printertui-bin
pkgver=$v
pkgrel=1
pkgdesc="$desc (terminal UI)"
arch=('x86_64' 'aarch64')
url="https://github.com/s0artak/PrinterTUI"
license=('MIT')
depends=('cups')
optdepends=('poppler: page previews'
            'libreoffice-fresh: other documents'
            'sane: USB scanners'
            'tesseract: searchable PDFs'
            'libheif: iPhone photos')
provides=('printertui')
conflicts=('printertui')
source_x86_64=("printertui-\$pkgver-x86_64::\$url/releases/download/v\$pkgver/printertui-linux-x86_64")
source_aarch64=("printertui-\$pkgver-aarch64::\$url/releases/download/v\$pkgver/printertui-linux-aarch64")
sha256sums_x86_64=('$lx')
sha256sums_aarch64=('$la')

package() {
    install -Dm755 "\$srcdir/printertui-\$pkgver-\$CARCH" "\$pkgdir/usr/bin/printertui"
}
EOF
(cd aur && makepkg --printsrcinfo > .SRCINFO)

mkdir -p homebrew
cat > homebrew/printertui.rb <<EOF
class Printertui < Formula
  desc "$desc"
  homepage "https://github.com/s0artak/PrinterTUI"
  version "$v"
  license "MIT"

  on_macos do
    on_arm do
      url "$base/printegui-macos-aarch64"
      sha256 "$ma"
    end
    on_intel do
      url "$base/printegui-macos-x86_64"
      sha256 "$mx"
    end
  end

  on_linux do
    depends_on "cups"
    on_arm do
      url "$base/printertui-linux-aarch64"
      sha256 "$la"
    end
    on_intel do
      url "$base/printertui-linux-x86_64"
      sha256 "$lx"
    end
  end

  def install
    bin.install Dir["print*"].first => "printertui"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/printertui --version")
  end
end
EOF

w="winget/manifests/s/s0artak/PrinterTUI/$v"
mkdir -p "$w"
cat > "$w/s0artak.PrinterTUI.yaml" <<EOF
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.version.1.10.0.schema.json
PackageIdentifier: s0artak.PrinterTUI
PackageVersion: $v
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.10.0
EOF
cat > "$w/s0artak.PrinterTUI.installer.yaml" <<EOF
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.installer.1.10.0.schema.json
PackageIdentifier: s0artak.PrinterTUI
PackageVersion: $v
InstallerType: portable
Commands:
- printertui
Installers:
- Architecture: x64
  InstallerUrl: $base/printegui-windows-x86_64.exe
  InstallerSha256: $(echo "$wx" | tr a-f A-F)
- Architecture: arm64
  InstallerUrl: $base/printegui-windows-aarch64.exe
  InstallerSha256: $(echo "$wa" | tr a-f A-F)
ManifestType: installer
ManifestVersion: 1.10.0
EOF
cat > "$w/s0artak.PrinterTUI.locale.en-US.yaml" <<EOF
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.defaultLocale.1.10.0.schema.json
PackageIdentifier: s0artak.PrinterTUI
PackageVersion: $v
PackageLocale: en-US
Publisher: s0artak
PublisherUrl: https://github.com/s0artak
PublisherSupportUrl: https://github.com/s0artak/PrinterTUI/issues
PackageName: PrinterTUI
PackageUrl: https://github.com/s0artak/PrinterTUI
License: MIT
LicenseUrl: https://github.com/s0artak/PrinterTUI/blob/main/LICENSE
ShortDescription: "$desc."
Description: "Prints PDFs, photos and documents with a preview, double-sided by hand when the printer has no duplexer, and scans from network or USB scanners to PDF, searchable PDF or PNG. 10 languages."
Moniker: printertui
Tags:
- printer
- printing
- scanner
- scanning
- pdf
ReleaseNotesUrl: https://github.com/s0artak/PrinterTUI/releases/tag/v$v
ManifestType: defaultLocale
ManifestVersion: 1.10.0
EOF
echo "written for $v"
