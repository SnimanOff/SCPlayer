[CmdletBinding()]
param([Parameter(Mandatory)][string]$Destination)

$ErrorActionPreference = 'Stop'
$version = '1.0.2903.40'
$sha256 = 'EF128016DD1E51C59178C827ED5B8AA3322C57AFA8675D930F8109505542AD74'
$url = "https://api.nuget.org/v3-flatcontainer/microsoft.web.webview2/$version/microsoft.web.webview2.$version.nupkg"
$archive = [IO.Path]::GetTempFileName()
try {
    Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $archive
    if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $sha256) {
        throw 'Microsoft.Web.WebView2 package checksum mismatch.'
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($archive)
    try {
        $files = @{
            'build/native/x64/WebView2Loader.dll' = 'WebView2Loader.dll'
            'LICENSE.txt' = 'WebView2-LICENSE.txt'
            'NOTICE.txt' = 'WebView2-NOTICE.txt'
        }
        $target = (New-Item -ItemType Directory -Force -Path $Destination).FullName
        foreach ($name in $files.Keys) {
            [IO.Compression.ZipFileExtensions]::ExtractToFile(
                $zip.GetEntry($name), (Join-Path $target $files[$name]), $true)
        }
    } finally { $zip.Dispose() }
} finally {
    Remove-Item -LiteralPath $archive -Force
}
