# Release builds and signing

`.github/workflows/release.yml` builds portable, signed downloads:

| File | Contents |
| --- | --- |
| `botabot-macos-arm64.zip` | `Botabot.app` (Apple Silicon), Developer ID signed and notarized |
| `botabot-windows-x64.zip` | `botabot/botabot.exe` signed with Azure Artifact Signing, plus `sidecar/` sources and the README |

Neither needs an installer or admin rights: unzip and run.

**To cut a release:** `git tag v0.1.0 && git push origin v0.1.0`. The workflow attaches both zips to a **draft**
GitHub release; check it and publish. To build without releasing, run **Release** by hand from the Actions tab
and download the artifacts from the run.

Every signing step is skipped when its secrets are missing. That way unsigned builds keep working while you set
signing up, one platform at a time.

## macOS: Developer ID and notarization

Needs a paid Apple Developer Program membership.

1. **Certificate.** In Xcode go to Settings → Accounts → Manage Certificates → **+ → Developer ID Application**
   (or create one at developer.apple.com). Then in Keychain Access, right-click it → Export → `.p12` with a password.
2. **Notary API key.** In App Store Connect go to Users and Access → Integrations → **App Store Connect API**,
   then generate a key with the *Developer* role. Download the `.p8`; you can only download it once. Note the
   **Key ID** and the **Issuer ID**.
3. **Repository secrets** (Settings → Secrets and variables → Actions → Secrets):

   | Secret | Value |
   | --- | --- |
   | `MACOS_CERTIFICATE_P12` | `base64 -i DeveloperID.p12 \| pbcopy` |
   | `MACOS_CERTIFICATE_PASSWORD` | the `.p12` export password |
   | `APPLE_API_KEY_P8` | `base64 -i AuthKey_XXXX.p8 \| pbcopy` |
   | `APPLE_API_KEY_ID` | Key ID |
   | `APPLE_API_ISSUER_ID` | Issuer ID |

`scripts/macos-sign.sh` imports the certificate into a throwaway keychain. It signs with the hardened runtime
and a secure timestamp, notarizes with `notarytool`, then staples the ticket so the app opens offline. You can
run the same script locally: without the env vars it signs ad hoc.

## Windows: Azure Artifact Signing

Artifact Signing (formerly Trusted Signing) is Microsoft's managed code-signing service, billed monthly. Its
certificates are trusted by Windows and build SmartScreen reputation. Microsoft has to validate your identity.
Check its current eligibility rules for individuals before signing up; at one point they were limited by
country.

1. **Azure.** Create an Artifact Signing **account** in a region, for example East US. Then complete
   **identity validation** (Public) and create a **certificate profile** (Public Trust).
2. **CI identity.** Create an Entra app registration (or a user-assigned managed identity) and add a
   **federated credential** for GitHub Actions:
   - organization `elevatdTraining`, repository `botabot` (moved from `samilton` on 2026-12-21; update the federated credential to match)
   - entity type *Tag*, or *Environment* if you add a release environment

   Assign it the **Artifact Signing Certificate Profile Signer** role on the signing account.
3. **Repository secrets:** `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_SUBSCRIPTION_ID`.
4. **Repository variables** (Settings → Secrets and variables → Actions → Variables):

   | Variable | Example |
   | --- | --- |
   | `ARTIFACT_SIGNING_ENDPOINT` | `https://eus.codesigning.azure.net/` (must match the account's region) |
   | `ARTIFACT_SIGNING_ACCOUNT` | the signing account's name |
   | `ARTIFACT_SIGNING_PROFILE` | the certificate profile's name |

The workflow logs in with OIDC, so no client secret is stored. It then signs `botabot.exe` with an RFC 3161
timestamp and fails the build if `Get-AuthenticodeSignature` doesn't report `Valid`.

## The SDK backend in release builds

The Claude Agent SDK's npm packages include a full platform-specific Claude binary (several hundred MB), so the
release builds don't bundle them. The default **CLI** backend only needs `claude` on your `PATH`.

For the **SDK** backend:

- **Windows:** run `npm ci` inside the unzipped `botabot/sidecar/` folder. Botabot finds it next to the exe.
- **macOS:** don't install into the signed `.app`, because changing its contents breaks the signature. Point
  Botabot at a checkout instead: `BOTABOT_SDK_BRIDGE=/path/to/botabot/sidecar/sdk-bridge.mjs`, after running
  `npm ci` there.
