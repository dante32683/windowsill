# Builds, signs, and removes the identity packages of Banners and Flip: sparse MSIX packages (a manifest and its
# assets, no program files) registered with an external location, which give the exes in that folder package
# identity (Microsoft Learn, "Grant package identity by packaging with external location manually").
#
# Windows registers such a package only when it is signed by a certificate the machine trusts; an unsigned one
# registers from loose files only in Developer Mode. So each install signs the package with a throwaway
# certificate, as scripts/uiaccess-install.psm1 signs the uiAccess copies (docs/decisions.md, 2026-11-17 "Banners
# and Flip sign their identity packages at install"):
#   - made in LocalMachine\My with a non-exportable key; a leaf (ca=false) with the code-signing EKU and the
#     digital-signature key usage, and the manifest's Publisher (CN=DanteMartin) as its exact subject, so the
#     package family names don't change
#   - its public half trusted in LocalMachine\TrustedPeople, which MSIX needs ("Create a certificate for package
#     signing"), never Root
#   - used to sign once, in a folder only administrators can write, then its private key destroyed
#   - removed by thumbprint once a newer one replaces it, and on uninstall
# The .msix is built at release time (New-IdentityPackage, with the Windows SDK's makeappx) and shipped unsigned.
# PowerShell's Set-AuthenticodeSignature can't sign an MSIX and signtool isn't on a clean Windows, so the signing
# is Windows' own SignerSignEx2 (mssign32.dll) with the APPX SIP's client data, below.
#
# Exports: New-IdentityPackage, Set-IdentityPackageSignature, Remove-IdentityCertificate, Test-IdentityCertificate,
# Assert-IdentityElevated.
#
# Like uiaccess-install.psm1 it runs under Windows PowerShell 5.1 (the suite installer's) and PowerShell 7: keep it
# to cmdlets both have, and to ASCII.

Set-StrictMode -Version Latest
# Module functions don't inherit the caller's preference, and a non-terminating failure here (a key or certificate
# that wasn't removed, a copy that didn't happen) must stop the install rather than carry on.
$ErrorActionPreference = 'Stop'

if (-not ('SillMsixSign' -as [type])) {
    # SignerSignEx2 for an MSIX, after Microsoft Learn's "How to programmatically sign an app package (C++)": the
    # file subject, the signing certificate from a store (SIGNER_CERT_STORE, policy CHAIN_NO_ROOT), SHA-256 (it must
    # match the package's block map hash, makeappx's default), and APPX_SIP_CLIENT_DATA pointing back at the same
    # parameters. Structures are laid out by hand in unmanaged memory, since the SIP data points at the parameters.
    # Constants from mssign32's headers: SIGNER_SUBJECT_FILE 1, SIGNER_CERT_STORE 2, SIGNER_CERT_POLICY_CHAIN_NO_ROOT
    # 8, SIGNER_NO_ATTR 0, CALG_SHA_256 0x800c.
    Add-Type @'
using System; using System.Runtime.InteropServices; using System.Security.Cryptography.X509Certificates;
public static class SillMsixSign {
 [StructLayout(LayoutKind.Sequential)] struct FileInfo { public uint cbSize; public IntPtr pwszFileName; public IntPtr hFile; }
 [StructLayout(LayoutKind.Sequential)] struct SubjectInfo { public uint cbSize; public IntPtr pdwIndex; public uint dwSubjectChoice; public IntPtr pSignerFileInfo; }
 [StructLayout(LayoutKind.Sequential)] struct CertStoreInfo { public uint cbSize; public IntPtr pSigningCert; public uint dwCertPolicy; public IntPtr hCertStore; }
 [StructLayout(LayoutKind.Sequential)] struct SignerCert { public uint cbSize; public uint dwCertChoice; public IntPtr pCertStoreInfo; public IntPtr hwnd; }
 [StructLayout(LayoutKind.Sequential)] struct SignatureInfo { public uint cbSize; public uint algidHash; public uint dwAttrChoice; public IntPtr pAttrAuthcode; public IntPtr psAuthenticated; public IntPtr psUnauthenticated; }
 [StructLayout(LayoutKind.Sequential)] struct SignEx2Params { public uint dwFlags; public IntPtr pSubjectInfo; public IntPtr pSigningCert; public IntPtr pSignatureInfo; public IntPtr pProviderInfo; public uint dwTimestampFlags; public IntPtr pszAlgorithmOid; public IntPtr pwszTimestampURL; public IntPtr pCryptAttrs; public IntPtr pSipData; public IntPtr pSignerContext; public IntPtr pCryptoPolicy; public IntPtr pReserved; }
 [StructLayout(LayoutKind.Sequential)] struct AppxSipClientData { public IntPtr pSignerParams; public IntPtr pAppxSipState; }
 [DllImport("mssign32.dll", ExactSpelling = true), DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
 static extern int SignerSignEx2(uint flags, IntPtr subject, IntPtr cert, IntPtr signature, IntPtr provider, uint timestampFlags, IntPtr timestampOid, IntPtr timestampUrl, IntPtr request, IntPtr sipData, IntPtr signerContext, IntPtr cryptoPolicy, IntPtr reserved);
 [DllImport("mssign32.dll", ExactSpelling = true), DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
 static extern int SignerFreeSignerContext(IntPtr context);
 static IntPtr Put<T>(T value, System.Collections.Generic.List<IntPtr> owned) {
  IntPtr p = Marshal.AllocHGlobal(Marshal.SizeOf(typeof(T))); owned.Add(p);
  Marshal.StructureToPtr(value, p, false); return p;
 }
 // Signs the package at path in place with cert, whose private key must be reachable through its store context.
 // Returns 0 or the failing HRESULT.
 public static int Sign(string path, X509Certificate2 cert) {
  var owned = new System.Collections.Generic.List<IntPtr>();
  IntPtr context = IntPtr.Zero, sip = IntPtr.Zero;
  try {
   IntPtr name = Marshal.StringToHGlobalUni(path); owned.Add(name);
   IntPtr index = Marshal.AllocHGlobal(4); owned.Add(index); Marshal.WriteInt32(index, 0);
   IntPtr contextSlot = Marshal.AllocHGlobal(IntPtr.Size); owned.Add(contextSlot); Marshal.WriteIntPtr(contextSlot, IntPtr.Zero);
   IntPtr file = Put(new FileInfo { cbSize = (uint)Marshal.SizeOf(typeof(FileInfo)), pwszFileName = name }, owned);
   IntPtr subject = Put(new SubjectInfo { cbSize = (uint)Marshal.SizeOf(typeof(SubjectInfo)), pdwIndex = index, dwSubjectChoice = 1, pSignerFileInfo = file }, owned);
   IntPtr store = Put(new CertStoreInfo { cbSize = (uint)Marshal.SizeOf(typeof(CertStoreInfo)), pSigningCert = cert.Handle, dwCertPolicy = 8 }, owned);
   IntPtr signer = Put(new SignerCert { cbSize = (uint)Marshal.SizeOf(typeof(SignerCert)), dwCertChoice = 2, pCertStoreInfo = store }, owned);
   IntPtr signature = Put(new SignatureInfo { cbSize = (uint)Marshal.SizeOf(typeof(SignatureInfo)), algidHash = 0x800c, dwAttrChoice = 0 }, owned);
   IntPtr parameters = Marshal.AllocHGlobal(Marshal.SizeOf(typeof(SignEx2Params))); owned.Add(parameters);
   sip = Put(new AppxSipClientData { pSignerParams = parameters }, owned);
   Marshal.StructureToPtr(new SignEx2Params { pSubjectInfo = subject, pSigningCert = signer, pSignatureInfo = signature, pSipData = sip, pSignerContext = contextSlot }, parameters, false);
   int hr = SignerSignEx2(0, subject, signer, signature, IntPtr.Zero, 0, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, sip, contextSlot, IntPtr.Zero, IntPtr.Zero);
   context = Marshal.ReadIntPtr(contextSlot);
   return hr;
  } finally {
   // The SIP hands back an IUnknown state object the caller releases (APPX_SIP_CLIENT_DATA.pAppxSipState).
   if (sip != IntPtr.Zero) { IntPtr state = Marshal.ReadIntPtr(sip, IntPtr.Size); if (state != IntPtr.Zero) Marshal.Release(state); }
   if (context != IntPtr.Zero) SignerFreeSignerContext(context);
   foreach (IntPtr p in owned) Marshal.FreeHGlobal(p);
   GC.KeepAlive(cert);
  }
 }
}
'@
}

# Each app's certificates carry this friendly name, which tells them apart from each other (both packages have
# the publisher CN=DanteMartin as their subject) and from any other certificate with that subject. Only an
# administrator can write LocalMachine's stores, so the name can be trusted for finding them. It ends with the account
# the package is registered for: Banners and Flip install per user, and removing one account's certificate must not
# take another's. A certificate from before 2026-12-19 names no account and counts as this one's.
function Get-FriendlyName([string]$App) { "windowsill $App identity package (throwaway) $([Security.Principal.WindowsIdentity]::GetCurrent().User.Value)" }
function Test-OwnCertificate([string]$App, $Certificate) {
    $Certificate.FriendlyName -in (Get-FriendlyName $App), "windowsill $App identity package (throwaway)"
}
$script:Stores = @('TrustedPeople', 'My')
# Windows itself adds a copy of the signing certificate, without the friendly name, to LocalMachine\CA (Intermediate
# Certification Authorities) when the package is signed or registered (seen in the VM, installer-stress devmode-off,
# 2026-11-17), so removal also clears that store, by the same thumbprints.
$script:CopyStores = @('CA')

function Assert-IdentityElevated {
    $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this from an elevated shell: the identity package is signed with a certificate the machine trusts (LocalMachine\TrustedPeople).'
    }
}

# The newest x64 makeappx.exe of the Windows SDK, or $null.
function Find-MakeAppx {
    $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    Get-ChildItem -Path (Join-Path $kits '*\x64\makeappx.exe') -ErrorAction SilentlyContinue |
        Sort-Object { [version]$_.Directory.Parent.Name } -ErrorAction SilentlyContinue |
        Select-Object -Last 1 -ExpandProperty FullName
}

# Packs $Source (a folder holding AppxManifest.xml and its Assets) into the unsigned $Destination .msix. /nv skips
# the check that the files the manifest names (the exes) are in the package, since they live in the external
# location (Microsoft Learn, as above). Needs the Windows SDK: a release build machine or a developer's PC.
function New-IdentityPackage {
    param([Parameter(Mandatory)][string]$Source, [Parameter(Mandatory)][string]$Destination)
    $makeappx = Find-MakeAppx
    if (-not $makeappx) { throw 'makeappx.exe (Windows SDK) is not installed, so the identity package cannot be built here. Build it on a machine with the SDK, or pass a built one.' }
    New-Item -ItemType Directory -Force -Path (Split-Path $Destination) | Out-Null
    # Continue here: with Stop, Windows PowerShell 5.1 would throw on makeappx's first stderr line before the exit
    # code and its whole message are known.
    $out = & { $ErrorActionPreference = 'Continue'; & $makeappx pack /o /nv /d $Source /p $Destination 2>&1 }
    if ($LASTEXITCODE -or -not (Test-Path -LiteralPath $Destination)) { throw "makeappx couldn't pack $Source ($LASTEXITCODE): $($out -join ' ')" }
    $Destination
}

# The Identity element of the package's own AppxManifest.xml.
function Get-PackageIdentity([string]$Path) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($Path)
    try {
        $entry = $zip.GetEntry('AppxManifest.xml')
        if (-not $entry) { throw "$Path has no AppxManifest.xml; is it an identity package?" }
        $reader = [IO.StreamReader]::new($entry.Open())
        try { [xml]$manifest = $reader.ReadToEnd() } finally { $reader.Dispose() }
        $manifest.Package.Identity
    } finally { $zip.Dispose() }
}

# Removes this account's certificates for $App from LocalMachine\TrustedPeople, My (with any private key left there), and CA (Windows'
# copies) by thumbprint: all of them, all but -Except (the one the new registration needs), or only -Only (a
# registration that failed). Returns a line per certificate removed.
function Remove-IdentityCertificate {
    param([Parameter(Mandatory)][string]$App, [string]$Except, [string]$Only)
    $thumbprints = @($script:Stores | ForEach-Object { Get-ChildItem "Cert:\LocalMachine\$_" } |
        Where-Object { (Test-OwnCertificate $App $_) -and $_.Thumbprint -ne $Except -and (-not $Only -or $_.Thumbprint -eq $Only) } |
        ForEach-Object Thumbprint | Select-Object -Unique)
    if ($Only -and $thumbprints -notcontains $Only) { $thumbprints += $Only }
    foreach ($thumbprint in $thumbprints) { Remove-CertificateCopies $App $thumbprint }
}

# Removes the certificate $Thumbprint from every store this module uses; a line per copy removed.
function Remove-CertificateCopies([string]$App, [string]$Thumbprint) {
    foreach ($store in $script:Stores + $script:CopyStores) {
        $path = "Cert:\LocalMachine\$store\$Thumbprint"
        if (-not (Test-Path -LiteralPath $path)) { continue }
        if ($store -eq 'My') { Remove-Item -LiteralPath $path -DeleteKey } else { Remove-Item -LiteralPath $path }
        "Removed $App's package certificate $Thumbprint from LocalMachine\$store."
    }
}

# Whether a certificate of $App's identity package for this account is in LocalMachine\TrustedPeople or My.
function Test-IdentityCertificate([string]$App) {
    [bool]($script:Stores | ForEach-Object { Get-ChildItem "Cert:\LocalMachine\$_" } | Where-Object { Test-OwnCertificate $App $_ })
}

# Only SYSTEM and Administrators, owned by Administrators, nothing inherited.
$script:SigningFolderSddl = 'O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)'

# A fresh folder under %windir%\Temp that only administrators can open, where the package is copied, checked, and
# signed. The install folders are the user's to write, so a normal-rights process could swap the file there between
# the identity check and the signature and get its own package signed by a certificate the machine trusts.
function New-SigningFolder {
    $folder = Join-Path $env:windir ('Temp\windowsill-sign-' + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $folder | Out-Null
    $acl = Get-Acl -LiteralPath $folder
    $acl.SetSecurityDescriptorSddlForm($script:SigningFolderSddl)
    Set-Acl -LiteralPath $folder -AclObject $acl
    # Windows\Temp lets any user create files in a new subfolder until the ACL above lands, and such a file stays its
    # creator's to change, so the folder must still be empty.
    if (Get-ChildItem -LiteralPath $folder -Force) {
        Remove-Item -LiteralPath $folder -Recurse -Force
        throw "Something wrote into the new signing folder $folder before it was locked to administrators; nothing was signed."
    }
    $folder
}

# Signs the unsigned identity package $Unsigned into $Destination with a new throwaway certificate for $App, whose
# public half stays trusted in TrustedPeople. The copy is checked and signed in an admin-only folder
# (New-SigningFolder) and only then copied to $Destination. Returns the certificate's thumbprint; the caller
# registers the package and then removes the older certificates (Remove-IdentityCertificate -Except), or this one
# when registration fails. On a failure here, everything it made is removed again, and $Destination is untouched
# unless the last copy itself failed.
function Set-IdentityPackageSignature {
    param([Parameter(Mandatory)][string]$App, [Parameter(Mandatory)][string]$Unsigned, [Parameter(Mandatory)][string]$Destination)
    Assert-IdentityElevated
    $made = $null
    $placing = $false
    $work = New-SigningFolder
    $package = Join-Path $work 'package.msix'
    try {
        Copy-Item -LiteralPath $Unsigned -Destination $package
        $identity = Get-PackageIdentity $package
        $made = New-SelfSignedCertificate -Type CodeSigningCert -Subject $identity.Publisher -FriendlyName (Get-FriendlyName $App) `
            -KeyAlgorithm RSA -KeyLength 2048 -HashAlgorithm SHA256 -KeyExportPolicy NonExportable -KeyUsage DigitalSignature `
            -TextExtension @('2.5.29.19={critical}{text}ca=false') -CertStoreLocation Cert:\LocalMachine\My `
            -NotAfter (Get-Date).AddYears(100)
        if ($made.Subject -cne $identity.Publisher) { throw "the certificate's subject $($made.Subject) isn't the package's publisher $($identity.Publisher)" }
        # Re-read through the provider so signing gets the store's own certificate context with its key.
        $cert = Get-Item -LiteralPath "Cert:\LocalMachine\My\$($made.Thumbprint)"
        # Trusted before signing, as the uiAccess copies' certificate is (signing first failed there).
        $trusted = [Security.Cryptography.X509Certificates.X509Store]::new('TrustedPeople', 'LocalMachine')
        $trusted.Open('ReadWrite')
        try {
            # The public half only: a certificate built from RawData carries no private key.
            $public = [Security.Cryptography.X509Certificates.X509Certificate2]::new($cert.RawData)
            $public.FriendlyName = Get-FriendlyName $App
            $trusted.Add($public)
        } finally { $trusted.Close() }
        $hr = [SillMsixSign]::Sign($package, $cert)
        if ($hr -ne 0) { throw ("SignerSignEx2 couldn't sign {0}: 0x{1:x8} {2}" -f $Unsigned, $hr, ([ComponentModel.Win32Exception]::new($hr)).Message) }
        # Its status isn't Valid (TrustedPeople isn't a root, so Authenticode calls the chain untrusted; MSIX accepts
        # it), but the signer must be this certificate.
        $signer = (Get-AuthenticodeSignature -FilePath $package).SignerCertificate
        if (-not $signer -or $signer.Thumbprint -ne $made.Thumbprint) { throw "$Unsigned isn't signed by the new certificate after signing" }
        Remove-Item -LiteralPath "Cert:\LocalMachine\My\$($made.Thumbprint)" -DeleteKey
        if (Test-Path -LiteralPath "Cert:\LocalMachine\My\$($made.Thumbprint)") { throw "the signing certificate $($made.Thumbprint) and its key are still in LocalMachine\My" }
        $placing = $true
        # A copy, not a move, so the file takes the install folder's permissions.
        Copy-Item -LiteralPath $package -Destination $Destination -Force
        $made.Thumbprint
    } catch {
        if ($made) {
            try { Remove-CertificateCopies $App $made.Thumbprint | Out-Null } catch { Write-Warning "Couldn't remove certificate $($made.Thumbprint): $_" }
        }
        if ($placing) { Remove-Item -LiteralPath $Destination -Force -ErrorAction SilentlyContinue }
        throw
    } finally {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Export-ModuleMember -Function New-IdentityPackage, Set-IdentityPackageSignature, Remove-IdentityCertificate, Test-IdentityCertificate, Assert-IdentityElevated
