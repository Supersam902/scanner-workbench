# Scanner Workbench releases on GitHub

Scanner Workbench releases are hosted at [Supersam902/scanner-workbench](https://github.com/Supersam902/scanner-workbench/releases). The Windows x86 build loads 32-bit J2534 04.04 vendor drivers and supports ELM-compatible serial and TCP connections. The separate OBD-II Dashboard release workflow builds the classic app for several platforms.

## Package from the checkout

Build the locked Rust project for `i686-pc-windows-gnu` using an x86 MinGW toolchain and run the test suite with the matching C compiler. From the repository root, package the result in PowerShell 7.

```powershell
./scripts/package-scanner.ps1 -Binary ./target/i686-pc-windows-gnu/release/scanner-workstation.exe
```

The script writes `dist/scanner-workbench-windows-x86.zip` and its `.sha256` file. The archive contains the app, code definitions, and license notices. Install the adapter vendor's driver separately.

## Publish the first build

1. [Scanner Workbench Windows x86](../.github/workflows/scanner-release.yml) runs for changes to `main` and for pull requests into `main`. You can also run it from the Actions tab. It uses Rust 1.99.1 and WinLibs GCC 16.2.0 for i686, runs the x86 tests, remaps build paths and checks the packages for credentials and scanner build paths. Branch builds and pull requests continue to upload the verified ZIP and checksum to Actions. A Workbench tag for Supersam902/scanner-workbench must target this repository for updates and pass the five-file release inventory check before upload. Enable **Run an isolated Windows upgrade test** on a manual run to check installation and restart in a scratch directory.
2. Add the new version's patch notes to `data/scanner/releases.json`, then push an annotated tag such as `workbench-v0.1.0` on the commit to release. The workflow embeds the version from the tag in the executable, runs the isolated upgrade test and creates a draft release with the ZIP, installer and feed. The permanent **Updates** tab shows the installed version and patch notes.
3. Verify the draft and publish it as the latest stable release to activate the shared [portable ZIP download](https://github.com/Supersam902/scanner-workbench/releases/latest/download/scanner-workbench-windows-x86.zip). Use a dedicated repository for this feed if other apps have their own release tags. [Linking to GitHub releases](https://docs.github.com/en/repositories/releasing-projects-on-github/linking-to-releases)

## Enable the installer and update feed

The Workbench workflow embeds `Supersam902/scanner-workbench` in the scanner on that repository. For a separate repository, set the Actions variable `SCANNER_WORKBENCH_UPDATE_REPOSITORY` to its `owner/name`. On a release tag it uses Velopack 1.2.161 to attach `ScannerWorkbenchApp-win-x86-Setup.exe`, `releases.win-x86.json`, and the matching full `.nupkg` alongside the ZIP. Publish all assets together to activate the [installer download](https://github.com/Supersam902/scanner-workbench/releases/latest/download/ScannerWorkbenchApp-win-x86-Setup.exe). The feed needs public access for automatic checks without a token. [Velopack update sources](https://docs.velopack.io/integrating/update-sources)

Install from Setup to use in-app updates. Updates are manual by default. Open **Updates → Check for updates** to download an available update, then choose **Restart to update**. Workbench checks for a staged package first. The public feed comes from the GitHub release marked Latest and the package download uses the version's `workbench-vMAJOR.MINOR.PATCH` tag.

If you opt into **Automatic updates at startup**, checks begin on the next launch. Once setup and the splash finish and Overview appears, a ready update starts a five-second countdown. Workbench installs it and restarts automatically. **Later** dismisses the countdown for that session. Starting diagnostic work or navigating away from Overview also defers it. The permanent **Updates** tab turns orange when an update is ready. **Stop diagnostics and restart to update** cancels current reads, saves captures and edited scan notes, releases the adapter, and stops the diagnostic worker before applying the update. A save failure opens the affected work for recovery. The installation lives under `ScannerWorkbenchApp`, separately from vehicle data in `%LOCALAPPDATA%\ScannerWorkbench`.

The Updates page bundles prior patch notes from `data/scanner/releases.json` for offline reading. Opening it refreshes all pages of published stable `workbench-vMAJOR.MINOR.PATCH` releases from the public GitHub API in a background thread. Successful results are cached in `release-notes.json` under the vehicle-data directory. A network or cache-write failure leaves the available notes readable and does not change update availability.

The current workflow produces unsigned Windows binaries. The scanner validates the feed's package ID, version, SHA-256 digest, and the package's Windows x86 manifest. [Velopack code signing](https://docs.velopack.io/packaging/signing)

## Verify an upgrade locally

Build two successive Windows x86 release binaries using `SCANNER_WORKBENCH_VERSION` and `--features scanner-update-smoke`. For each version, use `package-scanner.ps1` with a fresh output directory and the matching `-ExpectedVersion`. Run `package-scanner-installer.ps1 -ForLocalTest` against each staged `Scanner-Workbench` directory, with the matching `-Version` and an installed `vpk` 1.2.161. This produces an updater-enabled portable ZIP for isolation.

Run `scripts/test-scanner-update.ps1` with `-OldPortableZip` pointing to the older Velopack ZIP, `-NewFeed` pointing to the newer installer output directory, and `-OutputDirectory` pointing to a new scratch directory. The check runs the scanner's update code without a vehicle connection, rejects a truncated package, recovers from a corrupt cached download, restarts on the newer version, and verifies that saved settings survived. This complements a test of the published GitHub feed and the regular Setup installer.
