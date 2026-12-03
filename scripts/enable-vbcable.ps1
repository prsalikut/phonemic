# Re-enables VB-Audio "CABLE Input" (playback) and "CABLE Output" (recording) if they were
# disabled in Windows Sound settings. Uses the same API as the Sound control panel; no admin needed.
Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
[ComImport, Guid("f8679f50-850a-41cf-9c72-430f290290c8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IPolicyConfig {
  int a(); int b(); int c(); int d(); int e(); int f(); int g(); int h(); int i(); int j(); int k();
  [PreserveSig] int SetEndpointVisibility([MarshalAs(UnmanagedType.LPWStr)] string id, int visible);
}
[ComImport, Guid("870af99c-171d-4f9e-af0d-e63df40c2bc9")] class PolicyConfigClient {}
public static class Ep { public static int Show(string id) { return ((IPolicyConfig)new PolicyConfigClient()).SetEndpointVisibility(id, 1); } }
'@

$eps = Get-PnpDevice -Class AudioEndpoint | Where-Object { $_.FriendlyName -match '^CABLE (Input|Output) \(VB-Audio' }
if (-not $eps) { Write-Host "VB-Audio Virtual Cable not found. Install it from https://vb-audio.com/Cable/"; exit 1 }
foreach ($e in $eps) {
    $id = $e.InstanceId -replace '^SWD\\MMDEVAPI\\', ''
    $hr = [Ep]::Show($id)
    Write-Host ("{0}: {1}" -f $e.FriendlyName, $(if ($hr -eq 0) { 'enabled' } else { 'failed (0x{0:X})' -f $hr }))
}
