# Run by the tests at their end: takes the traces of their Firefox out of Windows.
$lab = 'LAB_DIR'
$installs = @(NEW_INSTALLS)

function Remove-Values($key, $pattern) {
    $item = Get-Item -LiteralPath $key -EA SilentlyContinue
    if ($item) {
        $item.GetValueNames() | ? { $_ -like $pattern } | % { Remove-ItemProperty -LiteralPath $key -Name $_ }
    }
}

Get-ChildItem 'HKCU:\Software\Mozilla\Firefox' -EA SilentlyContinue | % { Remove-Values $_.PSPath "$lab*" }

$windows = 'HKCU:\Software\Microsoft\Windows\CurrentVersion'
foreach ($install in $installs) {
    $key = Get-Item -LiteralPath "HKCU:\Software\Mozilla\Firefox\Installer\$install" -EA SilentlyContinue
    if ($key -and $key.ValueCount -eq 0 -and $key.SubKeyCount -eq 0) { Remove-Item -LiteralPath $key.PSPath }
    foreach ($place in 'Run', 'RunNotification', 'Explorer\FeatureUsage\AppBadgeUpdated', 'Explorer\FeatureUsage\AppSwitched', 'Search\JumplistData') {
        Remove-Values "$windows\$place" "*$install*"
    }
    Get-ChildItem "$windows\Start\TileProperties" -EA SilentlyContinue | ? { $_.Name -like "*$install*" } | Remove-Item -Recurse
    Get-ChildItem "$env:ProgramData\Mozilla-*" -EA SilentlyContinue | % {
        Get-ChildItem $_.FullName -Filter "*$install*" | Remove-Item -Recurse -Force
        Get-ChildItem "$($_.FullName)\updates" -Filter $install -EA SilentlyContinue | Remove-Item -Recurse -Force
    }
}

# Firefox registers for the notifications of Windows, with an id of its own for each install.
$classes = 'HKCU:\Software\Classes'
Get-ChildItem "$classes\AppUserModelId" -EA SilentlyContinue | ? { "$($_.GetValue('IconUri'))" -like "$lab\*" } | % {
    $id = $_.GetValue('CustomActivator')
    if ($id) { Remove-Item -LiteralPath "$classes\CLSID\$id", "$classes\AppID\$id" -Recurse -EA SilentlyContinue }
    Remove-Item -LiteralPath $_.PSPath -Recurse
}

$inside = $lab.Substring(2)
Get-ChildItem 'HKCU:\Software\Microsoft\Internet Explorer\LowRegistry\Audio\PolicyConfig\PropertyStore' -EA SilentlyContinue |
    ? { "$($_.GetValue(''))" -like "*$inside\*" } | Remove-Item -Recurse
