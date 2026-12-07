param(
    [ValidatePattern('^[A-Za-z]:$')]
    [Parameter(Mandatory=$true)]
    [string] $Volume,
    [string] $Manifest = (Join-Path $PSScriptRoot 'manifest.json'),
    [string] $Report = (Join-Path $PSScriptRoot 'result.json'),
    [ValidateRange(1, 50)]
    [int] $Rounds = 3
)

$ErrorActionPreference = 'Stop'
$fixture = Get-Content -LiteralPath $Manifest -Encoding UTF8 -Raw | ConvertFrom-Json
$letter = $Volume.Substring(0, 1)
$media = Get-Volume -DriveLetter $letter
if ($media.FileSystemLabel -ne $fixture.volumeLabel) {
    throw "Refusing to check a volume other than the disposable converter fixture."
}

Add-Type @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using Microsoft.Win32.SafeHandles;

public static class ConverterFixture {
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    public static extern SafeFileHandle CreateFileW(
        string name, uint desired, uint sharing, IntPtr security,
        uint disposition, uint flags, IntPtr template);

    public static string Digest(string path) {
        using (var handle = CreateFileW(path, 0x80000000, 7, IntPtr.Zero, 3, 0, IntPtr.Zero)) {
            if (handle.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error(), path);
            using (var stream = new FileStream(handle, FileAccess.Read))
            using (var hash = SHA256.Create()) {
                return BitConverter.ToString(hash.ComputeHash(stream)).Replace("-", "").ToLowerInvariant();
            }
        }
    }
}
'@

$results = @()
try {
    for ($round = 1; $round -le $Rounds; $round++) {
        $check = & chkdsk.exe $Volume 2>&1
        $exitCode = $LASTEXITCODE
        $results += [ordered]@{ round = $round; chkdskExit = $exitCode; chkdsk = @($check | ForEach-Object { "$_" }) }
        if ($exitCode -ne 0) { throw "chkdsk returned $exitCode in round $round" }

        foreach ($entry in $fixture.files) {
            $path = $Volume + '\' + $entry.path.Replace('/', '\')
            if ($entry.extended) { $path = '\\?\' + $path }
            $actual = [ConverterFixture]::Digest($path)
            if ($actual -ne $entry.sha256) { throw "Content differs at $($entry.path)" }
        }
        $first = & fsutil.exe file queryFileID "$Volume\link-root"
        if ($LASTEXITCODE -ne 0) { throw 'Could not query the first hard link ID.' }
        $second = & fsutil.exe file queryFileID "$Volume\link-other"
        if ($LASTEXITCODE -ne 0 -or ($first -join '') -ne ($second -join '')) {
            throw 'Hard link IDs differ.'
        }
        $time = (Get-Item -LiteralPath "$Volume\timestamp").LastWriteTimeUtc.ToFileTimeUtc()
        if ($time -ne [long] $fixture.modifiedFiletime) { throw 'Timestamp differs.' }
        $results[-1]['contentChecks'] = $fixture.files.Count
        $results[-1]['hardLinks'] = $true
        $results[-1]['timestamp'] = $true
    }
    @{ success = $true; results = $results } | ConvertTo-Json -Depth 6 |
        Set-Content -LiteralPath $Report -Encoding UTF8
} catch {
    @{ success = $false; error = $_.Exception.Message; results = $results } | ConvertTo-Json -Depth 6 |
        Set-Content -LiteralPath $Report -Encoding UTF8
    throw
}
