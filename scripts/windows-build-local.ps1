[CmdletBinding()]
param(
    [ValidateSet('doctor', 'restore', 'rust', 'bindings', 'dotnet', 'build', 'installer', 'zip', 'artifacts', 'run', 'call-tests', 'direct-file-tests', 'nearby-avatar-tests')]
    [string] $Command = 'artifacts'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$Core = Join-Path $Root 'core'
$Project = Join-Path $Root 'windows\IrisChat\IrisChat.csproj'
$Target = if ($env:IRIS_WINDOWS_TARGET) { $env:IRIS_WINDOWS_TARGET } else { 'x86_64-pc-windows-msvc' }
$Configuration = if ($env:IRIS_WINDOWS_DOTNET_CONFIG) { $env:IRIS_WINDOWS_DOTNET_CONFIG } else { 'Release' }
$RustProfile = if ($env:IRIS_WINDOWS_RUST_PROFILE) { $env:IRIS_WINDOWS_RUST_PROFILE } else { 'release' }
# v0.10.0+v0.29.4, pinned to its reviewed upstream commit.
$BindgenRef = if ($env:IRIS_WINDOWS_BINDGEN_CS_GIT_REF) { $env:IRIS_WINDOWS_BINDGEN_CS_GIT_REF } else { 'e4f18be96ca812571fd85fc39555646158b06b9c' }
if ($BindgenRef -notmatch '^[0-9a-fA-F]{40}$') {
    throw 'IRIS_WINDOWS_BINDGEN_CS_GIT_REF must be a full 40-character commit hash; mutable tags and branches are not supported.'
}
$VersionName = if ($env:IRIS_APP_VERSION_NAME) { $env:IRIS_APP_VERSION_NAME } else { '0.1.0' }
$VersionCode = if ($env:IRIS_APP_VERSION_CODE) { $env:IRIS_APP_VERSION_CODE } else { '1' }
$BuildSha = if ($env:IRIS_BUILD_GIT_SHA) { $env:IRIS_BUILD_GIT_SHA } else { 'unknown' }
$Dist = Join-Path $Root 'dist\windows'
. (Join-Path $PSScriptRoot 'windows-build-inputs.ps1')

function Invoke-Checked {
    param([scriptblock] $Script, [string] $Description)
    & $Script
    if ($LASTEXITCODE -ne 0) {
        throw "$Description failed with exit code $LASTEXITCODE"
    }
}

function Import-VisualStudioEnvironment {
    if (Get-Command link.exe -ErrorAction SilentlyContinue) { return }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path $vswhere)) { throw 'vswhere.exe was not found' }
    $install = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath |
        Select-Object -First 1
    if (-not $install) { throw 'Visual Studio C++ tools were not found' }
    $vcvars = Join-Path $install 'VC\Auxiliary\Build\vcvars64.bat'
    if (-not (Test-Path $vcvars)) { throw "vcvars64.bat was not found under $install" }
    cmd.exe /d /s /c "`"$vcvars`" >nul && set" | ForEach-Object {
        if ($_ -match '^([^=]+)=(.*)$') {
            Set-Item -Path "Env:$($matches[1])" -Value $matches[2]
        }
    }
    if (-not (Get-Command link.exe -ErrorAction SilentlyContinue)) {
        throw 'MSVC link.exe is unavailable after loading vcvars64.bat'
    }
}

function Add-ToolPaths {
    $paths = @(
        (Join-Path $env:USERPROFILE '.cargo\bin'),
        (Join-Path $env:USERPROFILE '.dotnet\tools'),
        'C:\Program Files\LLVM\bin',
        'C:\Program Files\CMake\bin',
        'C:\Program Files\NASM',
        'C:\Program Files (x86)\NSIS',
        'C:\Program Files\NSIS'
    )
    # Verified CI inputs keep priority; local developer fallbacks remain available.
    $env:PATH = ((@($env:PATH) + $paths) -join ';')
}

function Get-CargoTargetDirectory {
    if (-not $env:CARGO_TARGET_DIR) { return (Join-Path $Core 'target') }
    if ([IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) { return $env:CARGO_TARGET_DIR }
    return (Join-Path $Core $env:CARGO_TARGET_DIR)
}

function Get-PublishDirectory {
    $projectDir = Split-Path -Parent $Project
    $candidates = @(
        (Join-Path $projectDir "bin\x64\$Configuration\net8.0-windows10.0.17763.0\win-x64\publish"),
        (Join-Path $projectDir "bin\$Configuration\net8.0-windows10.0.17763.0\win-x64\publish")
    )
    foreach ($candidate in $candidates) {
        if (Test-Path $candidate) { return $candidate }
    }
    return $candidates[0]
}

function Get-VersionParts {
    $numeric = ($VersionName -split '[-+]')[0]
    $parts = @($numeric -split '\.')
    if ($parts.Count -gt 4 -or $parts.Count -eq 0) { throw "Unsupported Windows version: $VersionName" }
    foreach ($part in $parts) {
        $number = 0
        if (-not [int]::TryParse($part, [ref] $number) -or $number -lt 0 -or $number -gt 65535) {
            throw "Windows version components must be integers from 0 through 65535: $VersionName"
        }
    }
    while ($parts.Count -lt 4) { $parts += '0' }
    return $parts
}

function Invoke-Doctor {
    Import-VisualStudioEnvironment
    Add-ToolPaths
    foreach ($tool in @('rustc', 'cargo', 'dotnet', 'link.exe', 'clang.exe', 'cmake')) {
        $found = Get-Command $tool -ErrorAction SilentlyContinue
        if (-not $found) { throw "Required tool was not found: $tool" }
        Write-Host "[ok] $tool`: $($found.Source)"
    }
    Write-Host "[ok] target: $Target"
    Write-Host "[ok] repo: $Root"
}

function Build-Rust {
    Import-VisualStudioEnvironment
    Add-ToolPaths
    if (-not (Get-Command clang.exe -ErrorAction SilentlyContinue)) {
        throw 'The preinstalled LLVM clang.exe is required for native Rust dependencies.'
    }
    $compiler = if ($env:RUSTC) { $env:RUSTC } else { 'rustc' }
    $targetLib = & $compiler --print target-libdir --target $Target
    if ($LASTEXITCODE -ne 0 -or -not $targetLib -or
        -not (Test-Path (Join-Path $targetLib 'libstd-*.rlib'))) {
        throw "The selected Rust compiler has no installed standard library for $Target."
    }
    Push-Location $Core
    try {
        if ($RustProfile -eq 'release') {
            # Build cdylib alone so rustc applies full LTO instead of skipping
            # LTO because core/Cargo.toml also lists rlib in crate-type.
            Invoke-Checked { cargo rustc --lib --crate-type cdylib --locked --features desktop-media --target $Target --release } 'cargo rustc'
        } else {
            Invoke-Checked { cargo build --lib --locked --features desktop-media --target $Target } 'cargo build'
        }
    } finally {
        Pop-Location
    }
}

function Build-Bindings {
    Add-ToolPaths
    $cargoRoot = if ($env:CARGO_HOME) { [IO.Path]::GetFullPath($env:CARGO_HOME) } else { Join-Path $env:USERPROFILE '.cargo' }
    $bindgen = Get-PinnedBindgen -CargoRoot $cargoRoot -Revision $BindgenRef
    if (-not $bindgen) {
        Invoke-Checked {
            cargo install --root $cargoRoot uniffi-bindgen-cs --git https://github.com/NordSecurity/uniffi-bindgen-cs --rev $BindgenRef --locked
        } 'install uniffi-bindgen-cs'
        $bindgen = Get-PinnedBindgen -CargoRoot $cargoRoot -Revision $BindgenRef
        if (-not $bindgen) { throw 'Pinned uniffi-bindgen-cs was not installed.' }
    }
    $library = Join-Path (Get-CargoTargetDirectory) "$Target\$RustProfile\iris_chat_core.dll"
    if (-not (Test-Path $library)) { throw "Rust DLL was not found: $library" }
    $bindings = Join-Path $Root 'windows\IrisChat\Bindings'
    $frameworks = Join-Path $Root 'windows\IrisChat\Frameworks'
    Remove-Item $bindings -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force -Path $bindings, $frameworks | Out-Null
    Push-Location $Core
    try {
        Invoke-Checked {
            & $bindgen --library --out-dir $bindings --config (Join-Path $Core 'uniffi.toml') $library
        } 'uniffi-bindgen-cs'
    } finally {
        Pop-Location
    }
    Copy-Item $library (Join-Path $frameworks 'iris_chat_core.dll') -Force
}

function Restore-DotnetInputs {
    Add-ToolPaths
    Invoke-Checked { dotnet --info } 'record .NET toolchain'
    Invoke-Checked {
        dotnet restore $Project -r win-x64 --locked-mode --force `
            -p:RestoreForceEvaluate=false -p:Configuration=$Configuration
    } 'locked dotnet restore'
    $projectDirectory = Split-Path -Parent $Project
    Assert-PinnedDownloadPackages `
        -AssetsPath (Join-Path $projectDirectory 'obj\project.assets.json') `
        -PinsPath (Join-Path $projectDirectory 'sdk-packages.json')
}

function Build-Dotnet {
    param([switch] $InputsRestored)
    Add-ToolPaths
    if (-not $InputsRestored) { Restore-DotnetInputs }
    $parts = Get-VersionParts
    $assemblyVersion = $parts -join '.'
    $informationalVersion = "$VersionName+$BuildSha"
    # A killed SSH/controller session can strand the idle-gate app. Stop only
    # IrisChat processes launched from this build checkout before replacing DLLs.
    $appRoot = (Join-Path $Root 'windows\IrisChat') + [IO.Path]::DirectorySeparatorChar
    Get-Process -Name IrisChat -ErrorAction SilentlyContinue |
        Where-Object {
            $_.Path -and $_.Path.StartsWith($appRoot, [StringComparison]::OrdinalIgnoreCase)
        } |
        ForEach-Object {
            Write-Output ("Stopping stale build-host IrisChat process {0}" -f $_.Id)
            Stop-Process -Id $_.Id -Force
            Wait-Process -Id $_.Id -ErrorAction SilentlyContinue
        }
    Invoke-Checked {
        dotnet publish $Project -c $Configuration -r win-x64 --self-contained true --no-restore `
            -p:WindowsPackageType=None "-p:Version=$VersionName" `
            "-p:AssemblyVersion=$assemblyVersion" "-p:FileVersion=$assemblyVersion" `
            "-p:InformationalVersion=$informationalVersion"
    } 'dotnet publish'
    $publish = Get-PublishDirectory
    if (-not (Test-Path (Join-Path $publish 'IrisChat.exe'))) { throw "Published app was not found: $publish" }
    if (-not (Test-Path (Join-Path $publish 'Resources\IrisChat.ico') -PathType Leaf)) { throw 'Published app is missing its Start Menu icon' }
    if (-not (Test-Path (Join-Path $publish 'iris_chat_core.dll'))) { throw 'Published app is missing iris_chat_core.dll' }
}

function Build-All {
    Restore-DotnetInputs
    Build-Rust
    Build-Bindings
    Build-Dotnet -InputsRestored
}

function Build-Zip {
    $publish = Get-PublishDirectory
    if (-not (Test-Path $publish)) { throw "Publish directory was not found: $publish" }
    New-Item -ItemType Directory -Force -Path $Dist | Out-Null
    $output = Join-Path $Dist "iris-chat-v$VersionName-windows-x64.zip"
    Remove-Item $output -Force -ErrorAction SilentlyContinue
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $compressionLevel = if ([Enum]::GetNames([IO.Compression.CompressionLevel]) -contains 'SmallestSize') {
        [IO.Compression.CompressionLevel]::SmallestSize
    } else {
        [IO.Compression.CompressionLevel]::Optimal
    }
    $publishRoot = (Resolve-Path $publish).ProviderPath.TrimEnd('\', '/')
    $prefix = "$publishRoot\"
    $files = Get-ChildItem -Path $publishRoot -File -Recurse | Sort-Object FullName
    $archive = [IO.Compression.ZipFile]::Open($output, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in $files) {
            if (-not $file.FullName.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Unexpected file outside publish directory: $($file.FullName)"
            }
            $relative = $file.FullName.Substring($prefix.Length).Replace('\', '/')
            if ([string]::IsNullOrWhiteSpace($relative) -or $relative.Contains('\') -or $relative.StartsWith('/')) {
                throw "Invalid ZIP entry path: $relative"
            }
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $archive,
                $file.FullName,
                $relative,
                $compressionLevel
            )
        }
    } finally {
        $archive.Dispose()
    }
    if (-not (Test-Path $output)) { throw "ZIP was not produced: $output" }
    Write-Output $output
}

function Find-MakeNsis {
    Add-ToolPaths
    $command = Get-Command makensis.exe -ErrorAction SilentlyContinue
    if ($command) { return $command.Source }
    throw 'makensis.exe was not found; install NSIS first'
}

function Build-Installer {
    $publish = Get-PublishDirectory
    if (-not (Test-Path $publish)) { throw "Publish directory was not found: $publish" }
    $parts = Get-VersionParts
    $marketingVersion = ($parts[0..2] -join '.')
    $buildNumber = $parts[3]
    New-Item -ItemType Directory -Force -Path $Dist | Out-Null
    $output = Join-Path $Dist "iris-chat-v$VersionName-windows-x64-setup.exe"
    Remove-Item $output -Force -ErrorAction SilentlyContinue
    $nsiArgs = @(
        "/DIRIS_VERSION=$marketingVersion",
        "/DIRIS_BUILD_NUM=$buildNumber",
        "/DIRIS_PUBLISH_DIR=$publish",
        "/DIRIS_OUTPUT=$output",
        '/DIRIS_EXE_NAME=IrisChat.exe'
    )
    $icon = Join-Path $Root 'windows\IrisChat\Resources\IrisChat.ico'
    if (Test-Path $icon) { $nsiArgs += "/DIRIS_ICON_PATH=$icon" }
    $nsiArgs += (Join-Path $Root 'scripts\windows-installer.nsi')
    $makeNsis = Find-MakeNsis
    Invoke-Checked { & $makeNsis @nsiArgs } 'makensis'
    if (-not (Test-Path $output)) { throw "Installer was not produced: $output" }
    Write-Output $output
}

function Run-App {
    $exe = Join-Path (Get-PublishDirectory) 'IrisChat.exe'
    if (-not (Test-Path $exe)) { throw "App was not found: $exe" }
    Start-Process $exe
}

switch ($Command) {
    'doctor' { Invoke-Doctor }
    'restore' { Restore-DotnetInputs }
    'rust' { Build-Rust }
    'bindings' { Build-Bindings }
    'dotnet' { Build-Dotnet }
    'direct-file-tests' {
        Add-ToolPaths
        Invoke-Checked {
            dotnet run --project (Join-Path $Root 'windows\DirectFileTests\DirectFileTests.csproj') -c $Configuration -- (Join-Path $Root 'work\direct-files-ui')
        } 'Windows direct file transfer and UI tests'
    }
    'nearby-avatar-tests' {
        Add-ToolPaths
        Invoke-Checked {
            dotnet run --project (Join-Path $Root 'windows\NearbyAvatarTests\NearbyAvatarTests.csproj') -c $Configuration -- (Join-Path $Root 'work\nearby-avatar')
        } 'Windows nearby avatar and chat header tests'
    }
    'call-tests' {
        Import-VisualStudioEnvironment
        Add-ToolPaths
        Push-Location $Core
        $previousLto = $env:CARGO_PROFILE_RELEASE_LTO
        $previousCodegenUnits = $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS
        $previousStrip = $env:CARGO_PROFILE_RELEASE_STRIP
        try {
            # Avoid a second 9m+ single-threaded fat-LTO link for the unit-test binary
            # while keeping optimized desktop_call codec checks (Build-Rust retains full LTO).
            $env:CARGO_PROFILE_RELEASE_LTO = 'off'
            $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '16'
            $env:CARGO_PROFILE_RELEASE_STRIP = 'none'
            Invoke-Checked { cargo test --locked --release --features desktop-media --target $Target --lib desktop_call -- --nocapture } 'desktop media tests'
        } finally {
            if ($null -eq $previousLto) { Remove-Item Env:CARGO_PROFILE_RELEASE_LTO -ErrorAction SilentlyContinue } else { $env:CARGO_PROFILE_RELEASE_LTO = $previousLto }
            if ($null -eq $previousCodegenUnits) { Remove-Item Env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS -ErrorAction SilentlyContinue } else { $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = $previousCodegenUnits }
            if ($null -eq $previousStrip) { Remove-Item Env:CARGO_PROFILE_RELEASE_STRIP -ErrorAction SilentlyContinue } else { $env:CARGO_PROFILE_RELEASE_STRIP = $previousStrip }
            Pop-Location
        }
        Invoke-Checked { dotnet run --project (Join-Path $Root 'windows\CallTests\CallTests.csproj') -c Release -- (Join-Path $Root 'work\call-ui') } 'Windows call UI tests'
    }
    'build' { Build-All }
    'installer' { Build-Installer }
    'zip' { Build-Zip }
    'artifacts' { Build-All; Build-Installer; Build-Zip }
    'run' { Run-App }
}
