[CmdletBinding()]
param(
    [ValidatePattern('^[a-z0-9-]+$')]
    [string]$Suffix = 'trial-kit'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$versionMatch = Select-String -LiteralPath (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"'
if (-not $versionMatch) { throw '无法读取项目版本' }
$version = $versionMatch.Matches[0].Groups[1].Value
if ($version -notmatch '^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$') { throw '版本号格式不适合打包' }
$dist = [IO.Path]::GetFullPath((Join-Path $root 'dist'))
$releaseName = "PeriphHub-v$version-win-x64.zip"
$releaseZip = Join-Path $dist $releaseName
$releaseSums = Join-Path $dist "PeriphHub-v$version-SHA256SUMS.txt"
$sumLine = Get-Content -LiteralPath $releaseSums | Where-Object { ($_ -split '\s+', 2)[1] -eq $releaseName }
if (@($sumLine).Count -ne 1) { throw '找不到唯一的冻结版本校验和' }
$expectedHash = ($sumLine -split '\s+', 2)[0]
if ((Get-FileHash -LiteralPath $releaseZip -Algorithm SHA256).Hash -ne $expectedHash) {
    throw '冻结版本压缩包校验失败，未生成试用包'
}

$outputName = "PeriphHub-v$version-$Suffix.zip"
$outputZip = Join-Path $dist $outputName
$outputSums = Join-Path $dist "PeriphHub-v$version-$Suffix.sha256"
if ((Test-Path -LiteralPath $outputZip) -or (Test-Path -LiteralPath $outputSums)) {
    throw "试用包已存在，保留原文件；请用 -Suffix 指定新的名称：$outputName"
}
$stage = [IO.Path]::GetFullPath((Join-Path $dist ('trial-stage-' + [Guid]::NewGuid().ToString('N'))))
# 清理只作用于本次随机创建的临时目录，不能沿版本字符串删除外部路径。
if (-not $stage.StartsWith($dist.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw '试用临时目录超出 dist'
}

try {
    [IO.Compression.ZipFile]::ExtractToDirectory($releaseZip, $stage)
    $binaryHashes = @{}
    foreach ($binaryName in @('PeriphHub.exe', 'PeriphHubDiagnose.exe')) {
        $binaryPath = Join-Path $stage $binaryName
        $binaryVersion = (Get-Item -LiteralPath $binaryPath).VersionInfo.FileVersion.Trim()
        if ($binaryVersion -ne $version) { throw "冻结程序版本错误：$binaryName" }
        $binaryHashes[$binaryName] = (Get-FileHash -LiteralPath $binaryPath -Algorithm SHA256).Hash
    }
    Copy-Item -LiteralPath (Join-Path $root 'README.md'), (Join-Path $root 'CONTRIBUTING.md'), (Join-Path $root 'TRIAL.md') -Destination $stage
    Copy-Item -LiteralPath (Join-Path $root 'TRIAL.md') -Destination (Join-Path $stage '先读我.md')
    Copy-Item -LiteralPath (Join-Path $root 'TRIAL.txt') -Destination (Join-Path $stage '先读我.txt')
    # 反馈模板只有一份来源，另存纯文本方便直接用记事本填写。
    $feedback = Get-Content -LiteralPath (Join-Path $root 'docs\problem-feedback.md') -Raw
    $feedbackTemplate = [regex]::Match($feedback, '(?s)```text\r?\n(.*?)\r?\n```')
    if (-not $feedbackTemplate.Success) { throw '反馈文档缺少纯文本填写模板' }
    $feedbackTemplate.Groups[1].Value | Set-Content -LiteralPath (Join-Path $stage '问题反馈.txt') -Encoding utf8BOM
    foreach ($document in Get-ChildItem -LiteralPath (Join-Path $root 'docs') -File -Recurse) {
        $relativePath = $document.FullName.Substring($root.Length + 1)
        $documentDest = Join-Path $stage $relativePath
        New-Item -ItemType Directory -Path (Split-Path -Parent $documentDest) -Force | Out-Null
        Copy-Item -LiteralPath $document.FullName -Destination $documentDest
    }
    # 试用资料只能补说明，程序必须逐字节保持冻结版本。
    foreach ($binaryName in $binaryHashes.Keys) {
        if ((Get-FileHash -LiteralPath (Join-Path $stage $binaryName) -Algorithm SHA256).Hash -ne $binaryHashes[$binaryName]) {
            throw "试用资料修改了冻结程序：$binaryName"
        }
    }
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $outputZip
    ('{0}  {1}' -f (Get-FileHash -LiteralPath $outputZip -Algorithm SHA256).Hash.ToLowerInvariant(), $outputName) |
        Set-Content -LiteralPath $outputSums -Encoding ascii
    Write-Host "试用包：$outputZip"
    Write-Host "校验和：$outputSums"
}
finally {
    if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
}
