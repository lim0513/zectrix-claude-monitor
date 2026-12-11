# Build whisper.cpp with the Vulkan backend into vendor\whisper-vulkan\ (bundled by package.ps1).
# Portable: CPU code for every x64 level (picked at run time), Vulkan as a loadable backend,
# so a PC without a Vulkan driver falls back to the CPU instead of failing.
#
# Needs: Vulkan SDK (winget install KhronosGroup.VulkanSDK), Visual Studio C++ tools, git.
# Builds in a short path: the Vulkan shader generator breaks on paths near MAX_PATH.
param([string]$Tag = 'b5907', [string]$Work = "$env:USERPROFILE\wb")
$ErrorActionPreference = 'Stop'
$out = Join-Path $PSScriptRoot 'vendor\whisper-vulkan'

if (-not $env:VULKAN_SDK) {
    $env:VULKAN_SDK = (Get-ChildItem C:\VulkanSDK -Directory | Sort-Object Name | Select-Object -Last 1).FullName
}
$env:Path = "$env:VULKAN_SDK\Bin;$env:Path"
$cmake = (Get-Command cmake -ErrorAction SilentlyContinue).Source
if (-not $cmake) {
    $cmake = Get-ChildItem 'C:\Program Files\Microsoft Visual Studio' -Recurse -Filter cmake.exe -ErrorAction SilentlyContinue |
        Select-Object -First 1 -ExpandProperty FullName
}

New-Item -ItemType Directory -Force $Work | Out-Null
$src = Join-Path $Work 'src'
if (-not (Test-Path $src)) { git clone --depth 1 --branch $Tag https://github.com/ggml-org/whisper.cpp.git $src }
$build = Join-Path $Work 'p'
& $cmake -S $src -B $build -DGGML_VULKAN=ON -DGGML_NATIVE=OFF -DGGML_BACKEND_DL=ON -DGGML_CPU_ALL_VARIANTS=ON `
    -DBUILD_SHARED_LIBS=ON -DWHISPER_BUILD_TESTS=OFF -DWHISPER_SDL2=OFF
if ($LASTEXITCODE) { throw 'cmake configure failed' }
& $cmake --build $build --config Release --target whisper-cli -j 12
if ($LASTEXITCODE) { throw 'cmake build failed' }

Remove-Item -Recurse -Force $out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $out | Out-Null
$bin = Join-Path $build 'bin\Release'
Copy-Item "$bin\whisper-cli.exe", "$bin\whisper.dll", "$bin\ggml*.dll" $out
Copy-Item (Join-Path $src 'LICENSE') (Join-Path $out 'LICENSE-whisper.cpp.txt')
Set-Content (Join-Path $out 'VERSION.txt') "whisper.cpp $Tag, Vulkan (SDK $(Split-Path $env:VULKAN_SDK -Leaf)), portable CPU variants"
Get-ChildItem $out | ForEach-Object { "{0,-28} {1,10:N0}" -f $_.Name, $_.Length }
