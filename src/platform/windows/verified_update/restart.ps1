$ErrorActionPreference = 'Stop'

function Test-InstalledRelease($display, $version, $msi) {
    if ($msi -eq 1 -and $display -match '^([0-9]+\.[0-9]+\.[0-9]+)\.[0-9]+$') {
        $display = $Matches[1]
    }
    return $display -eq $version
}

function Invoke-Update {
    $old = [Diagnostics.Process]::GetProcessById([int]$env:TCDESK_GUI_PID)
    # Pin the original process before elevation so a reused PID cannot delay restart.
    $null = $old.Handle
    $exe = $env:TCDESK_EXE
    $name = [IO.Path]::GetFileNameWithoutExtension($exe)
    $directory = [IO.Path]::GetDirectoryName($exe)
    $msi = [int]$env:TCDESK_MSI
    $code = 1
    $message = 'The update failed. Download the installer and try again.'
    try {
        $runner = New-Object Diagnostics.ProcessStartInfo
        $runner.FileName = $env:TCDESK_CMD
        $runner.Arguments = $env:TCDESK_CMD_ARGS
        $runner.WorkingDirectory = [IO.Path]::GetDirectoryName($runner.FileName)
        $runner.UseShellExecute = $true
        $runner.Verb = 'runas'
        $runner.WindowStyle = 'Hidden'
        $installer = [Diagnostics.Process]::Start($runner)
        $installer.WaitForExit()
        if ($installer.ExitCode -ne 0) {
            $code = $installer.ExitCode
            if ($code -eq 1641 -or $code -eq 3010) {
                $message = 'Restart Windows to finish the update.'
            }
            throw $message
        }
        if (!$old.WaitForExit(5000)) { exit 1 }

        $machine = [Microsoft.Win32.Registry]::LocalMachine
        $key = $env:TCDESK_KEY
        if ($msi -eq 1) { $key = 'Software\' + $name + '\InstallState\' + $name }
        $entry = $machine.OpenSubKey($key)
        if ($entry.GetValue('InstallLocation').TrimEnd('\') -ne $directory -or
            $entry.GetValue('WindowsInstaller') -ne $msi) { throw $message }
        if ($msi -eq 1) {
            $product = [guid]::Parse($entry.GetValue('MsiProductCode')).ToString('B')
            $entry = $machine.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\Uninstall\' + $product)
        }
        if ($entry.GetValue('DisplayName') -ne $name -or $entry.GetValue('WindowsInstaller') -ne $msi -or
            !(Test-InstalledRelease ($entry.GetValue('DisplayVersion')) $env:TCDESK_VERSION $msi) -or
            ![IO.File]::Exists($exe) -or
            ([IO.File]::GetAttributes($exe) -band [IO.FileAttributes]::ReparsePoint)) { throw $message }

        $service = Get-Service -Name $name -ErrorAction SilentlyContinue
        if ($env:TCDESK_SERVICE -eq '1') {
            $service.WaitForStatus('Running', [TimeSpan]::FromSeconds(15))
        } elseif ($service -and $service.Status -ne 'Stopped') { throw $message }

        $message = 'The update finished. Open the app from the Start menu.'
        $gui = New-Object Diagnostics.ProcessStartInfo
        $gui.FileName = $exe
        $gui.WorkingDirectory = $directory
        $gui.UseShellExecute = $false
        foreach ($key in 'CMD','CMD_ARGS','GUI_PID','EXE','KEY','VERSION','MSI','SERVICE','TRAY') {
            $gui.EnvironmentVariables.Remove('TCDESK_' + $key)
        }
        $null = [Diagnostics.Process]::Start($gui)
        if ($env:TCDESK_TRAY -eq '1') {
            $gui.Arguments = '--tray'
            $null = [Diagnostics.Process]::Start($gui)
        }
        exit 0
    } catch {
        if ($_.Exception.GetBaseException().NativeErrorCode -eq 1223) { $code = 1223 }
        if ($old.HasExited) {
            Add-Type -AssemblyName System.Windows.Forms
            $null = [Windows.Forms.MessageBox]::Show($message, $name)
        }
        exit $code
    }
}
