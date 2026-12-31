$ErrorActionPreference = 'Stop'

$appName = 'Git Graph Studio'
$srcDir = $PSScriptRoot
$srcExe = Join-Path $srcDir 'git-graph-studio.exe'
$installDir = Join-Path $env:LOCALAPPDATA 'Programs\GitGraphStudio'
$targetExe = Join-Path $installDir 'git-graph-studio.exe'

if (-not (Test-Path -LiteralPath $srcExe -PathType Leaf)) {
    Write-Host '[错误] 未找到 git-graph-studio.exe，请将 install.bat、install.ps1 与它放在同一目录后重试。'
    exit 1
}

Write-Host "正在安装 $appName 到："
Write-Host "  $installDir"

try {
    New-Item -ItemType Directory -Path $installDir -Force | Out-Null
    Copy-Item -LiteralPath $srcExe -Destination $targetExe -Force
} catch {
    Write-Host '[错误] 复制失败，请先关闭正在运行的 Git Graph Studio 后重试。'
    exit 1
}

$srcReadme = Join-Path $srcDir 'README.md'
if (Test-Path -LiteralPath $srcReadme -PathType Leaf) {
    Copy-Item -LiteralPath $srcReadme -Destination (Join-Path $installDir 'README.md') -Force
}

try {
    $shell = New-Object -ComObject WScript.Shell
    $linkDirs = @(
        [Environment]::GetFolderPath('Desktop'),
        [Environment]::GetFolderPath('Programs')
    )
    foreach ($dir in $linkDirs) {
        $linkPath = Join-Path $dir "$appName.lnk"
        $shortcut = $shell.CreateShortcut($linkPath)
        $shortcut.TargetPath = $targetExe
        $shortcut.WorkingDirectory = $installDir
        $shortcut.IconLocation = $targetExe
        $shortcut.Description = $appName
        $shortcut.Save()
    }
    Write-Host '已创建桌面与开始菜单快捷方式。'
} catch {
    Write-Host "[警告] 快捷方式创建失败，可直接运行：$targetExe"
}

Write-Host '是否将安装目录加入用户 PATH（便于命令行启动）？[Y/N]' -NoNewline
$answer = Read-Host
if ($answer -match '^[Yy]') {
    try {
        $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        $rawPath = [string]$envKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $parts = @($rawPath -split ';' | Where-Object { $_ -ne '' })
        $normalized = $installDir.TrimEnd('\')
        $exists = @($parts | Where-Object { $_.TrimEnd('\') -ieq $normalized }).Count -gt 0
        if ($exists) {
            Write-Host '安装目录已在用户 PATH 中，无需重复添加。'
        } else {
            $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
            try { $kind = $envKey.GetValueKind('Path') } catch { }
            $envKey.SetValue('Path', ((@($parts + $installDir)) -join ';'), $kind)
            Write-Host '已加入用户 PATH，重新打开命令行窗口生效。'
            try {
                Add-Type -Namespace GitGraphNative -Name NativeMethods -MemberDefinition '[DllImport("user32.dll", CharSet = CharSet.Auto)] public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);'
                $broadcastResult = [UIntPtr]::Zero
                [GitGraphNative.NativeMethods]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 0x0002, 5000, [ref]$broadcastResult) | Out-Null
            } catch { }
        }
        $envKey.Close()
    } catch {
        Write-Host "[警告] 写入用户 PATH 失败，可稍后手动添加目录：$installDir"
    }
}

Write-Host ''
Write-Host "安装完成，可从桌面或开始菜单启动 $appName。"
Write-Host '重复运行本脚本即可覆盖升级；卸载时删除快捷方式与安装目录。'
exit 0
