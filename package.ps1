# Build the portable release: dist\cc-monitor\ (unzipped, ready to run) and
# dist\cc-monitor-<version>-win-x64.zip. The zip carries whisper-cli with the Vulkan backend
# (vendor\whisper-vulkan, see build-whisper.ps1) but not the model or settings:
# cc-monitor.exe creates config.toml and downloads the model itself on first start.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$env:Path += ";$env:USERPROFILE\.cargo\bin"

cargo build --release
if ($LASTEXITCODE) { throw 'cargo build failed' }

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$out = 'dist\cc-monitor'
$zip = "dist\cc-monitor-$version-win-x64.zip"

# Keep what a previous run of dist\cc-monitor downloaded or wrote (whisper\, data\, config.toml).
New-Item -ItemType Directory -Force "$out\licenses", "$out\whisper" | Out-Null
Copy-Item target\release\cc-monitor.exe $out -Force
Copy-Item vendor\whisper-vulkan\*.exe, vendor\whisper-vulkan\*.dll "$out\whisper" -Force
Copy-Item vendor\whisper-vulkan\LICENSE-whisper.cpp.txt "$out\licenses" -Force
Copy-Item package\使用说明.txt $out -Force
Copy-Item assets\fonts\*-OFL.txt "$out\licenses" -Force
Copy-Item licenses\*.txt "$out\licenses" -Force
Copy-Item LICENSE "$out\licenses\LICENSE-cc-monitor.txt" -Force

$stage = Join-Path $env:TEMP "cc-monitor-package"
Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$stage\cc-monitor\licenses", "$stage\cc-monitor\whisper" | Out-Null
Copy-Item "$out\cc-monitor.exe", "$out\使用说明.txt" "$stage\cc-monitor"
Copy-Item "$out\licenses\*" "$stage\cc-monitor\licenses"
Copy-Item vendor\whisper-vulkan\*.exe, vendor\whisper-vulkan\*.dll "$stage\cc-monitor\whisper"
Remove-Item $zip -ErrorAction SilentlyContinue
Compress-Archive -Path "$stage\cc-monitor" -DestinationPath $zip
Remove-Item -Recurse -Force $stage
Get-Item $zip | ForEach-Object { "{0}  {1:N1} MB" -f $_.FullName, ($_.Length / 1MB) }
