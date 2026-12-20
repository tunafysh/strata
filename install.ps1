$ErrorActionPreference = "Stop"

$Repo = "https://github.com/tunafysh/strata"
$ReleaseUrl = "$Repo/releases/latest/download"

function Info($Message) {
    Write-Host "Info: $Message" -ForegroundColor Blue
}

function Warn($Message) {
    Write-Host "Warning: $Message" -ForegroundColor Yellow
}

function Error-Exit($Message) {
    Write-Host "Error: $Message" -ForegroundColor Red
    exit 1
}

# Detect architecture
$Architecture = switch ($env:PROCESSOR_ARCHITECTURE) {
    "AMD64" { "x86_64" }
    "ARM64" { "aarch64" }
    default { Error-Exit "Unsupported architecture: $env:PROCESSOR_ARCHITECTURE" }
}

$Target = "windows-$Architecture"
$Asset = "strata-$Target.zip"
$DownloadUrl = "$ReleaseUrl/$Asset"

Info "Detected platform: $Target"

# Check administrator privileges
$Identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$Principal = [Security.Principal.WindowsPrincipal]::new($Identity)
$IsAdmin = $Principal.IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)

if ($IsAdmin) {
    $TargetPath = Join-Path $env:ProgramFiles "Strata"
    $PathScope = "Machine"
    Info "Installing system-wide."
}
else {
    $TargetPath = Join-Path $env:LOCALAPPDATA "Programs\Strata"
    $PathScope = "User"
    Info "Installing for current user."
}

# Prepare temporary directory
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ([guid]::NewGuid())
New-Item -ItemType Directory -Path $TempDir | Out-Null

try {
    $ArchivePath = Join-Path $TempDir $Asset

    # Download
    Info "Downloading Strata..."
    Invoke-WebRequest -Uri $DownloadUrl -OutFile $ArchivePath

    # Extract
    Info "Extracting archive..."
    Expand-Archive -Path $ArchivePath -DestinationPath $TempDir -Force

    $Executable = Join-Path $TempDir "strata.exe"

    if (!(Test-Path $Executable)) {
        Error-Exit "strata.exe was not found in the archive."
    }

    # Install
    Info "Installing Strata to $TargetPath..."
    New-Item -ItemType Directory -Path $TargetPath -Force | Out-Null

    Copy-Item $Executable (Join-Path $TargetPath "strata.exe") -Force

    # Verify
    $InstalledExecutable = Join-Path $TargetPath "strata.exe"

    if (Test-Path $InstalledExecutable) {
        Info "Strata installed successfully!"
        & $InstalledExecutable --version
    }
    else {
        Error-Exit "Installation failed."
    }

    # Update PATH
    $CurrentPath = [Environment]::GetEnvironmentVariable("Path", $PathScope)

    $PathEntries = @($CurrentPath -split ";" | Where-Object { $_ })

    if ($PathEntries -notcontains $TargetPath) {
        $NewPath = (@($PathEntries) + $TargetPath) -join ";"

        [Environment]::SetEnvironmentVariable(
            "Path",
            $NewPath,
            $PathScope
        )

        Info "Added $TargetPath to $PathScope PATH."
    }

    # Update current session PATH
    if (($env:Path -split ";") -notcontains $TargetPath) {
        $env:Path = "$TargetPath;$env:Path"
    }

    # PowerShell completions
    Info "Generating PowerShell completions..."
    & $InstalledExecutable completions powershell

    Info "Installation complete!"

}
finally {
    Remove-Item $TempDir -Recurse -Force -ErrorAction SilentlyContinue
}
