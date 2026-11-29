using System;
using System.Formats.Asn1;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Security.Cryptography.Pkcs;
using System.Security.Cryptography.X509Certificates;

public static class DdgAuthenticode
{
    [DllImport("crypt32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CryptQueryObject(uint objectType, [MarshalAs(UnmanagedType.LPWStr)] string path,
        uint contentFlags, uint formatFlags, uint flags, IntPtr encoding, IntPtr content,
        IntPtr format, IntPtr store, out IntPtr message, IntPtr context);

    [DllImport("crypt32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CryptMsgGetParam(IntPtr message, uint type, uint index, byte[] data, ref uint size);

    [DllImport("crypt32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CryptMsgClose(IntPtr message);

    private static SignedCms ReadEmbedded(string path)
    {
        const uint fileObject = 1, signedEmbedded = 1 << 10, binaryFormat = 1 << 1, encodedMessage = 29;
        if (!CryptQueryObject(fileObject, path, signedEmbedded, binaryFormat, 0,
            IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, out var message, IntPtr.Zero))
            throw new CryptographicException(Marshal.GetHRForLastWin32Error());
        try
        {
            uint size = 0;
            if (!CryptMsgGetParam(message, encodedMessage, 0, null, ref size))
                throw new CryptographicException(Marshal.GetHRForLastWin32Error());
            var bytes = new byte[size];
            if (!CryptMsgGetParam(message, encodedMessage, 0, bytes, ref size))
                throw new CryptographicException(Marshal.GetHRForLastWin32Error());
            var cms = new SignedCms();
            cms.Decode(bytes);
            return cms;
        }
        finally { CryptMsgClose(message); }
    }

    private const string Sha256 = "2.16.840.1.101.3.4.2.1";

    private static void Require(bool ok, string message)
    {
        if (!ok) throw new CryptographicException(message);
    }

    // SignTool first verifies the file digest, SIP policy and timestamp binding. This checks the
    // exact embedded signer and timestamp format rather than accepting a catalog or legacy countersignature.
    public static void Verify(string path, string publisherSubject, string issuerSha256)
    {
        var cms = ReadEmbedded(path);
        Require(cms.ContentInfo.ContentType.Value == "1.3.6.1.4.1.311.2.1.4" && cms.SignerInfos.Count == 1,
            "Expected exactly one embedded Authenticode signer.");
        var signer = cms.SignerInfos[0];
        Require(signer.DigestAlgorithm.Value == Sha256 && signer.Certificate != null &&
            signer.Certificate.Subject == publisherSubject, "Unexpected signer digest or publisher subject.");
        var indirect = new AsnReader(cms.ContentInfo.Content, AsnEncodingRules.BER).ReadSequence();
        indirect.ReadEncodedValue(); // SpcAttributeTypeAndOptionalValue
        Require(indirect.ReadSequence().ReadSequence().ReadObjectIdentifier() == Sha256, "Expected a SHA-256 file digest.");

        SignedCms timestamp = null;
        foreach (CryptographicAttributeObject attribute in signer.UnsignedAttributes)
        {
            if (attribute.Oid.Value == "1.3.6.1.4.1.311.2.4.1")
                throw new CryptographicException("Unexpected nested Authenticode signature.");
            if (attribute.Oid.Value != "1.3.6.1.4.1.311.3.3.1") continue;
            Require(timestamp == null && attribute.Values.Count == 1, "Expected one RFC 3161 timestamp.");
            timestamp = new SignedCms();
            timestamp.Decode(attribute.Values[0].RawData);
        }
        Require(timestamp != null && timestamp.ContentInfo.ContentType.Value == "1.2.840.113549.1.9.16.1.4" &&
            timestamp.SignerInfos.Count == 1, "Missing RFC 3161 TSTInfo.");
        var info = new AsnReader(timestamp.ContentInfo.Content, AsnEncodingRules.DER).ReadSequence();
        Require(info.ReadInteger() == 1, "Unexpected RFC 3161 version.");
        info.ReadObjectIdentifier(); // TSA policy
        var imprint = info.ReadSequence();
        Require(imprint.ReadSequence().ReadObjectIdentifier() == Sha256 &&
            CryptographicOperations.FixedTimeEquals(imprint.ReadOctetString(), SHA256.HashData(signer.GetSignature())),
            "RFC 3161 imprint does not match the Authenticode signature.");
        info.ReadInteger(); // serial
        var signedAt = info.ReadGeneralizedTime();

        using var chain = new X509Chain();
        chain.ChainPolicy.ExtraStore.AddRange(cms.Certificates);
        chain.ChainPolicy.VerificationTime = signedAt.UtcDateTime;
        chain.ChainPolicy.ApplicationPolicy.Add(new Oid("1.3.6.1.5.5.7.3.3"));
        chain.ChainPolicy.RevocationMode = X509RevocationMode.Online;
        chain.ChainPolicy.RevocationFlag = X509RevocationFlag.ExcludeRoot;
        Require(chain.Build(signer.Certificate) && chain.ChainElements.Count >= 2 &&
            chain.ChainElements[1].Certificate.GetCertHashString(HashAlgorithmName.SHA256) == issuerSha256,
            "Unexpected or untrusted Authenticode issuer chain.");
    }
}
