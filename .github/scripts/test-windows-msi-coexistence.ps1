[CmdletBinding(DefaultParameterSetName = 'Install')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Install')][string] $TcDeskMsi,
    [Parameter(Mandatory, ParameterSetName = 'Preflight')][switch] $PreflightOnly
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'This installer test requires a disposable GitHub-hosted Windows runner.'
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if (!$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'The installer test requires an elevated runner account.'
}

function Write-MsiDatabaseError($Installer, [string] $Operation, [System.Management.Automation.ErrorRecord] $Failure) {
    Write-Warning "Windows Installer database operation failed ($Operation)."
    Write-Warning $Failure.ScriptStackTrace
    try {
        $record = $Installer.LastErrorRecord()
        if ($null -ne $record) {
            $fields = for ($index = 1; $index -le $record.FieldCount; $index++) {
                $record.StringData($index)
            }
            Write-Warning ('Windows Installer error record [{0}]' -f ($fields -join ' | '))
            [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($record)
        }
    } catch {
        Write-Warning "Could not read the Windows Installer error record. $($_.Exception.Message)"
    }
}

function Get-MsiIdentity([string] $Path) {
    $installer = New-Object -ComObject WindowsInstaller.Installer
    $query = 'SELECT `Property`, `Value` FROM `Property`'
    try {
        $database = $installer.OpenDatabase($Path, 0)
        $view = $database.OpenView($query)
        [void]$view.Execute()
    } catch {
        Write-MsiDatabaseError $installer "reading '$Path' with $query" $_
        throw
    }
    $properties = @{}
    while ($record = $view.Fetch()) {
        $name = $record.StringData(1)
        if ($name -in 'ProductName', 'ProductVersion', 'ProductCode', 'UpgradeCode') {
            $properties[$name] = $record.StringData(2)
        }
    }
    [void]$view.Close()
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($view)
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($database)
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($installer)
    foreach ($name in 'ProductName', 'ProductVersion', 'ProductCode', 'UpgradeCode') {
        if (!$properties.ContainsKey($name)) {
            throw "MSI '$Path' is missing the $name property."
        }
    }
    foreach ($name in 'ProductCode', 'UpgradeCode') {
        $properties[$name] = [guid]::Parse($properties[$name]).ToString('B').ToUpperInvariant()
    }
    $properties
}

function Update-MsiTable($Installer, $Database, [string] $Query) {
    try {
        $view = $Database.OpenView($Query)
        [void]$view.Execute()
    } catch {
        Write-MsiDatabaseError $Installer $Query $_
        throw
    }
    [void]$view.Close()
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($view)
}

function Set-MsiUpgradeBound($Installer, $Database, [string] $ActionProperty, [int] $VersionField, [string] $Version) {
    $query = 'SELECT `UpgradeCode`, `VersionMin`, `VersionMax`, `Language`, `Attributes`, `Remove`, `ActionProperty` FROM `Upgrade` WHERE `ActionProperty` = ''{0}''' -f $ActionProperty
    $msiViewModifyReplace = 4
    try {
        $view = $Database.OpenView($query)
        [void]$view.Execute()
        $record = $view.Fetch()
        if ($null -eq $record) { throw "The MSI Upgrade table is missing $ActionProperty." }
        $record.StringData($VersionField) = $Version
        [void]$view.Modify($msiViewModifyReplace, $record)
    } catch {
        Write-MsiDatabaseError $Installer "replacing the upgrade row selected by $query" $_
        throw
    }
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($record)
    [void]$view.Close()
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($view)
}

function New-MajorUpgradeFixture($Package) {
    $path = Join-Path $env:RUNNER_TEMP 'tcdesk-major-upgrade-test.msi'
    Copy-Item -LiteralPath $Package.Msi -Destination $path
    $version = [version]$Package.ProductVersion
    $nextVersion = "$($version.Major).$($version.Minor).$($version.Build + 1)"
    $productCode = [guid]::NewGuid().ToString('B').ToUpperInvariant()
    $packageCode = [guid]::NewGuid().ToString('B').ToUpperInvariant()

    $installer = New-Object -ComObject WindowsInstaller.Installer
    $database = $installer.OpenDatabase($path, 1)
    Update-MsiTable $installer $database ('UPDATE `Property` SET `Value` = ''{0}'' WHERE `Property` = ''ProductVersion''' -f $nextVersion)
    Update-MsiTable $installer $database ('UPDATE `Property` SET `Value` = ''{0}'' WHERE `Property` = ''ProductCode''' -f $productCode)
    Set-MsiUpgradeBound $installer $database 'WIX_UPGRADE_DETECTED' 3 $nextVersion
    Set-MsiUpgradeBound $installer $database 'WIX_DOWNGRADE_DETECTED' 2 $nextVersion
    try {
        $summary = $database.SummaryInformation(1)
        $summary.Property(9) = $packageCode
        [void]$summary.Persist()
        [void]$database.Commit()
    } catch {
        Write-MsiDatabaseError $installer "committing the major-upgrade fixture '$path'" $_
        throw
    }
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($summary)
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($database)
    [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($installer)

    $fixture = Get-MsiIdentity $path
    if ($fixture.UpgradeCode -ne $Package.UpgradeCode -or $fixture.ProductCode -ne $productCode -or $fixture.ProductVersion -ne $nextVersion) {
        throw 'The MSI major-upgrade fixture has the wrong identity.'
    }
    $upgrade = $Package.Clone()
    $upgrade.Msi = $path
    $upgrade.ProductCode = $productCode
    $upgrade.ProductVersion = $nextVersion
    $upgrade
}

function Get-MsiServiceDiagnostics([string] $Log) {
    $actions = '(SetPropertyServiceStop|SetPropertyIsServiceRunning|CreateStartService|TryStopDeleteService|InstallFinalize)'
    $startOutcomes = @{ created = 'created'; started = 'start request accepted'; running = 'running' }
    foreach ($line in Get-Content -LiteralPath $Log) {
        if ($line -match "^Action start [0-9:]+: $actions\.\s*$") {
            "$($Matches[1]) started"
        } elseif ($line -match "^Action ended [0-9:]+: $actions\. Return value ([0-9]+)\.\s*$") {
            "$($Matches[1]) ended with MSI return value $($Matches[2])"
        } elseif ($line -match "^MSI .*: Skipping action: $actions \(condition is false\)\s*$") {
            "$($Matches[1]) skipped because its condition was false"
        } elseif ($line -match "^MSI .*: CustomAction $actions returned actual error code ([0-9]+)") {
            "$($Matches[1]) returned Win32 error $($Matches[2])"
        } elseif ($line -match 'SetPropertyFromConfig:\s+ManagedService policy enabled service startup\.\s*$') {
            'ManagedService policy enabled service startup'
        } elseif ($line -match 'CreateStartService:\s+(OpenSCManager|CreateService) failed \(([0-9]+)\)\s*$') {
            "$($Matches[1]) failed with Win32 error $($Matches[2])"
        } elseif ($line -match 'CreateStartService:\s+Failed to start service: (TcDesk|RustDesk), error: (0x[0-9a-f]+)\s*$') {
            "StartService for $($Matches[1]) failed with Win32 error $($Matches[2])"
        } elseif ($line -match 'CreateStartService:\s+Service "(TcDesk|RustDesk)" is (created|started|running)\.\s*$') {
            "Service $($Matches[1]) $($startOutcomes[$Matches[2]])"
        } elseif ($line -match 'CreateStartService:\s+Service "(TcDesk|RustDesk)" is not running, try create and start service by shell\s*$') {
            "Service $($Matches[1]) retrying with sc.exe"
        }
    }
}

function Invoke-Msi([string] $Action, [string] $Target, [string] $Options = '') {
    $log = Join-Path $env:RUNNER_TEMP "tcdesk-msi-$([guid]::NewGuid()).log"
    $arguments = "$Action `"$Target`" /qn /norestart /l*v `"$log`" $Options"
    Write-Host "MSI $Action $Target logs to $log"
    $process = Start-Process msiexec.exe -ArgumentList $arguments -Wait -PassThru
    $diagnostics = Join-Path $env:RUNNER_TEMP 'tcdesk-msi-coexistence-diagnostics.txt'
    try {
        Add-Content -LiteralPath $diagnostics -Value "MSI $Action exited with $($process.ExitCode) ($([IO.Path]::GetFileName($log)))"
        Get-MsiServiceDiagnostics $log | Add-Content -LiteralPath $diagnostics
    } catch {
        Write-Warning 'Could not summarize MSI service diagnostics.'
    }
    if ($process.ExitCode -ne 0) {
        throw "MSI $Action failed for $Target with exit code $($process.ExitCode). Log $log"
    }
}

function Get-InstallInfo($Package) {
    Get-ItemProperty -LiteralPath "HKLM:\Software\$($Package.Name)\InstallState\$($Package.Name)"
}

function Confirm-Installation($Package, [string] $ServiceStatus = 'Running') {
    $state = Get-InstallInfo $Package
    if ($state.MsiProductCode -ne $Package.ProductCode -or $state.InstallLocation.TrimEnd('\') -ne $Package.InstallDir) {
        throw "$($Package.Name) has the wrong installer registry identity."
    }
    if (!(Test-Path -LiteralPath $Package.Executable -PathType Leaf)) {
        throw "$($Package.Name) executable is missing."
    }
    if (!(Test-Path -LiteralPath "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$($Package.ProductCode)")) {
        throw "$($Package.Name) is missing from Windows Installer registration."
    }
    $uri = $Package.Name.ToLowerInvariant()
    $command = (Get-Item -LiteralPath "HKLM:\Software\Classes\$uri\shell\open\command").GetValue('')
    if (!$command.StartsWith('"' + $Package.Executable + '"', [StringComparison]::OrdinalIgnoreCase)) {
        throw "$uri links are registered to the wrong executable."
    }

    $service = Get-Service -Name $Package.Name
    try {
        $service.WaitForStatus($ServiceStatus, [TimeSpan]::FromSeconds(25))
    } finally {
        $service.Dispose()
    }
    $servicePath = (Get-CimInstance Win32_Service -Filter "Name='$($Package.Name)'").PathName
    if (!$servicePath.StartsWith('"' + $Package.Executable + '"', [StringComparison]::OrdinalIgnoreCase)) {
        throw "$($Package.Name) service points to the wrong executable."
    }
    for ($attempt = 0; $attempt -lt 20; $attempt++) {
        $rules = @(Get-NetFirewallRule -DisplayName "$($Package.Name) Service" -ErrorAction SilentlyContinue)
        $directions = @($rules | Where-Object Action -eq Allow | ForEach-Object {
            $program = ($_ | Get-NetFirewallApplicationFilter).Program
            if ([Environment]::ExpandEnvironmentVariables($program) -eq $Package.Executable) { $_.Direction }
        })
        if ($directions -contains 'Inbound' -and $directions -contains 'Outbound') { return }
        Start-Sleep -Milliseconds 250
    }
    throw "$($Package.Name) firewall rules do not point to its executable."
}

function Confirm-Removed($Package) {
    if ((Get-Service -Name $Package.Name -ErrorAction SilentlyContinue) -or
        (Test-Path -LiteralPath $Package.Executable) -or
        (Test-Path -LiteralPath "HKLM:\Software\$($Package.Name)\InstallState\$($Package.Name)") -or
        (Test-Path -LiteralPath "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$($Package.ProductCode)") -or
        (Test-Path -LiteralPath "HKLM:\Software\Classes\$($Package.Name.ToLowerInvariant())\shell\open\command")) {
        throw "$($Package.Name) is still registered after uninstall."
    }
}

function Test-OrdinaryAccount($Package) {
    $account = 'TcDeskMsiSmoke'
    $password = ConvertTo-SecureString ("$(New-Guid)aZ9#") -AsPlainText -Force
    $probe = Join-Path $env:ProgramData "tcdesk-smoke-$([guid]::NewGuid()).ps1"
    $user = New-LocalUser -Name $account -Password $password
    try {
        $usersSid = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
        if (!(Get-LocalGroupMember -SID $usersSid | Where-Object SID -eq $user.SID)) {
            Add-LocalGroupMember -SID $usersSid -Member $user
        }
        @'
param([string] $Executable, [string] $ProductCode)
$ErrorActionPreference = 'Stop'
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { exit 1 }
sc.exe stop TcDesk | Out-Null
if ($LASTEXITCODE -ne 5) { exit 2 }
Start-Process -FilePath $Executable -ArgumentList '--uninstall-service' -Wait
Start-Process -FilePath $Executable -ArgumentList '--option stop-service Y' -Wait
$uninstall = Start-Process msiexec.exe -ArgumentList "/x $ProductCode /qn /norestart" -Wait -PassThru
if ($uninstall.ExitCode -notin 5, 740, 1603, 1625, 1925) { exit 3 }
exit 0
'@ | Set-Content -LiteralPath $probe
        $credential = [pscredential]::new("$env:COMPUTERNAME\$account", $password)
        $arguments = "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$probe`" -Executable `"$($Package.Executable)`" -ProductCode $($Package.ProductCode)"
        $probeProcess = Start-Process powershell.exe -Credential $credential -ArgumentList $arguments -WorkingDirectory $env:SystemRoot -Wait -PassThru
        if ($probeProcess.ExitCode -ne 0) {
            throw "Ordinary-account service test failed with exit code $($probeProcess.ExitCode)."
        }
    } finally {
        Remove-Item -LiteralPath $probe -ErrorAction SilentlyContinue
        Remove-LocalUser -Name $account
    }
}

$stockMsi = Join-Path $env:RUNNER_TEMP 'rustdesk-1.5.3-x86_64.msi'
$stockUrl = 'https://github.com/rustdesk/rustdesk/releases/download/1.5.3/rustdesk-1.5.3-x86_64.msi'
$stockSha = '27f6bfb48a93d524860dd7f4a79e349be14b6dc71295746cf132a060ba4869c8'
Invoke-WebRequest -Uri $stockUrl -OutFile $stockMsi -UseBasicParsing
if ((Get-FileHash -LiteralPath $stockMsi -Algorithm SHA256).Hash -ne $stockSha) {
    throw 'The reference RustDesk MSI SHA-256 differs from the release digest.'
}

$stock = Get-MsiIdentity $stockMsi
if ($PreflightOnly) {
    if ($stock.ProductName -ne 'RustDesk') { throw 'The reference MSI has the wrong product name.' }
    $null = New-MajorUpgradeFixture @{
        Msi = $stockMsi
        ProductVersion = $stock.ProductVersion
        UpgradeCode = $stock.UpgradeCode
    }
    Write-Host 'Windows Installer can read and update the reference MSI database.'
    return
}

$tcdesk = Get-MsiIdentity (Resolve-Path -LiteralPath $TcDeskMsi).Path
if ($stock.ProductName -ne 'RustDesk' -or $tcdesk.ProductName -ne 'TcDesk' -or
    $stock.ProductCode -eq $tcdesk.ProductCode -or $stock.UpgradeCode -eq $tcdesk.UpgradeCode) {
    throw 'The two MSIs must have distinct product, upgrade, and product-name identities.'
}

$products = @(
    @{Name = 'RustDesk'; Msi = $stockMsi; ProductCode = $stock.ProductCode},
    @{
        Name = 'TcDesk'
        Msi = (Resolve-Path -LiteralPath $TcDeskMsi).Path
        ProductCode = $tcdesk.ProductCode
        ProductVersion = $tcdesk.ProductVersion
        UpgradeCode = $tcdesk.UpgradeCode
    }
)
foreach ($product in $products) {
    $product.InstallDir = Join-Path $env:ProgramFiles $product.Name
    $product.Executable = Join-Path $product.InstallDir "$($product.Name).exe"
    Confirm-Removed $product
}
$upgrade = New-MajorUpgradeFixture $products[1]

$policyPath = 'HKLM:\Software\Policies\TonyCloud\TcDesk'
if (Test-Path -LiteralPath $policyPath) { throw 'Unexpected existing TcDesk machine policy.' }
$firewallGroup = "TcDesk installer test $([guid]::NewGuid())"
try {
    foreach ($product in $products) {
        New-NetFirewallRule -DisplayName "$firewallGroup $($product.Name)" -Group $firewallGroup `
            -Direction Outbound -Action Block -Program $product.Executable | Out-Null
    }
    New-Item -Path $policyPath -Force | Out-Null
    New-ItemProperty -Path $policyPath -Name ManagedService -PropertyType DWord -Value 1 | Out-Null

    Write-Host 'Installing RustDesk first, then TcDesk.'
    foreach ($product in $products) {
        Invoke-Msi /i $product.Msi 'PRINTER=0 FIREWALLRULES=1'
        Confirm-Installation $product
    }
    $stockHash = (Get-FileHash -LiteralPath $products[0].Executable).Hash
    Confirm-Installation $products[0]
    Test-OrdinaryAccount $products[1]
    Confirm-Installation $products[1]

    Set-Service -Name TcDesk -StartupType Manual
    Stop-Service -Name TcDesk
    Confirm-Installation $products[1] 'Stopped'
    Invoke-Msi /i $products[1].Msi 'REINSTALL=ALL REINSTALLMODE=amus PRINTER=0 FIREWALLRULES=1'
    Confirm-Installation $products[1] 'Stopped'
    if ((Get-CimInstance Win32_Service -Filter "Name='TcDesk'").StartMode -ne 'Manual') {
        throw 'The reinstall did not preserve the administrator-selected service startup type.'
    }
    Write-Host 'Upgrading stopped TcDesk in place.'
    Invoke-Msi /i $upgrade.Msi 'PRINTER=0 FIREWALLRULES=1'
    Confirm-Installation $upgrade 'Stopped'
    if ((Get-CimInstance Win32_Service -Filter "Name='TcDesk'").StartMode -ne 'Manual') {
        throw 'The major upgrade did not preserve the administrator-selected service startup type.'
    }
    if (Test-Path -LiteralPath "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$($products[1].ProductCode)") {
        throw 'The major upgrade left the old TcDesk MSI registered.'
    }
    Confirm-Installation $products[0]
    if ((Get-FileHash -LiteralPath $products[0].Executable).Hash -ne $stockHash) {
        throw 'Reinstalling TcDesk changed the RustDesk executable.'
    }
    Start-Service -Name TcDesk
    Confirm-Installation $upgrade

    Invoke-Msi /x $upgrade.ProductCode
    Confirm-Removed $upgrade
    Confirm-Installation $products[0]
    Invoke-Msi /x $products[0].ProductCode
    Confirm-Removed $products[0]

    Write-Host 'Installing TcDesk first, then RustDesk.'
    Invoke-Msi /i $products[1].Msi 'PRINTER=0 FIREWALLRULES=1'
    Invoke-Msi /i $products[0].Msi 'PRINTER=0 FIREWALLRULES=1'
    $products | ForEach-Object { Confirm-Installation $_ }
    Invoke-Msi /x $products[0].ProductCode
    Confirm-Removed $products[0]
    Confirm-Installation $products[1]
    Invoke-Msi /x $products[1].ProductCode
    Confirm-Removed $products[1]
} finally {
    foreach ($product in @($upgrade) + $products) {
        if (Test-Path -LiteralPath "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$($product.ProductCode)") {
            try { Invoke-Msi /x $product.ProductCode } catch { Write-Warning $_ }
        }
    }
    Remove-Item -LiteralPath $policyPath -Recurse -ErrorAction SilentlyContinue
    Get-NetFirewallRule -Group $firewallGroup -ErrorAction SilentlyContinue | Remove-NetFirewallRule
}
