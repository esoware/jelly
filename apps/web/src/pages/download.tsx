import { IconApple, IconArrowDownToLine, IconLinux, IconWindows } from "@jelly/icons"

import downloadArt from "@/assets/download.avif"
import { BUILDS, checksumsUrl, downloadUrl, useLatestVersion } from "@/lib/release.ts"
import { NEW_TAB, RELEASES_URL } from "@/lib/site.ts"
import { PLATFORM_NAMES, useSystem } from "@/lib/system.ts"
import { Banner } from "@/ui/banner.tsx"
import { LinkButton } from "@/ui/link-button.tsx"

const HASH_COMMANDS = [
    { platform: "windows", command: "Get-FileHash <file>" },
    { platform: "macos", command: "shasum -a 256 <file>" },
    { platform: "linux", command: "sha256sum <file>" },
] as const

const PLATFORMS = [
    {
        platform: "windows",
        icon: IconWindows,
        firstRun:
            "There is nothing to install, so just open the file. If Windows shows a warning, choose More info, then Run anyway.",
    },
    {
        platform: "macos",
        icon: IconApple,
        firstRun:
            "Drag Jelly into Applications and open it. If macOS blocks it, go to Privacy & Security in System Settings and choose Open Anyway.",
    },
    {
        platform: "linux",
        icon: IconLinux,
        firstRun:
            "Make the AppImage executable and open it, or install the deb or rpm. Jelly needs a keyring such as GNOME Keyring or KWallet.",
    },
] as const

export function DownloadPage() {
    const system = useSystem()
    const version = useLatestVersion()
    const detected =
        system === undefined || system === null
            ? undefined
            : BUILDS[system.platform].find((build) => build.architecture === system.architecture)

    return (
        <div className="page-gutter space-y-3 pt-10">
            <Banner art={downloadArt} align="start" isFirst>
                <h1 className="text-display">Download Jelly</h1>
                <p className="mt-1.5 mb-5 text-lead">
                    {version === null ? "Latest version" : `Version ${version}`}
                </p>
                <div className="min-h-12 max-w-prose">
                    {system === null ? (
                        <p>
                            Jelly runs on desktop computers. Open this page on yours, or pick a file
                            below.
                        </p>
                    ) : null}
                    {system === undefined || system === null || detected === undefined ? null : (
                        <LinkButton href={downloadUrl(detected, version)} variant="inverted">
                            <IconArrowDownToLine />
                            Download for {PLATFORM_NAMES[system.platform]}
                        </LinkButton>
                    )}
                    {system?.architecture === null ? (
                        <div className="flex flex-wrap gap-2">
                            {BUILDS[system.platform].map((build) => (
                                <LinkButton
                                    key={build.name}
                                    href={downloadUrl(build, version)}
                                    variant="inverted"
                                >
                                    <IconArrowDownToLine />
                                    Download for {build.name}
                                </LinkButton>
                            ))}
                        </div>
                    ) : null}
                </div>
            </Banner>

            {PLATFORMS.map(({ platform, icon: PlatformIcon, firstRun }) => (
                <section
                    key={platform}
                    className="grid gap-x-12 gap-y-6 rounded-xl bg-surface p-6 md:grid-cols-[1fr_1.5fr] md:p-8"
                >
                    <div className="space-y-2">
                        <h2 className="flex items-center gap-2.5 text-title">
                            <PlatformIcon className="size-5" />
                            {PLATFORM_NAMES[platform]}
                        </h2>
                        <p className="text-pretty text-fg-muted">{firstRun}</p>
                    </div>
                    <ul className="grid content-center gap-2 sm:grid-cols-2">
                        {BUILDS[platform].map((build) => (
                            <li key={`${build.name} ${build.architecture}`}>
                                <a
                                    href={downloadUrl(build, version)}
                                    data-detected={build === detected}
                                    className="flex items-center gap-3 rounded-lg bg-hover px-4 py-3 transition-colors hover:bg-active data-[detected=true]:bg-accent data-[detected=true]:text-accent-fg data-[detected=true]:hover:bg-accent-hover"
                                >
                                    <span className="min-w-0 flex-1">
                                        <span className="block font-medium">{build.name}</span>
                                        <span className="block text-caption opacity-75">
                                            {build.detail}
                                        </span>
                                    </span>
                                    <IconArrowDownToLine className="size-4 opacity-75" />
                                </a>
                            </li>
                        ))}
                    </ul>
                </section>
            ))}

            <section className="grid gap-x-12 gap-y-6 rounded-xl bg-surface p-6 md:grid-cols-[1fr_1.5fr] md:p-8">
                <div className="space-y-2">
                    <h2 className="text-title">Check your download</h2>
                    <p className="text-pretty text-fg-muted">
                        Jelly is not signed by a publisher your system knows, so the warning looks
                        the same for a file someone tampered with. Check the file before you open
                        it.
                    </p>
                </div>
                <div className="space-y-5">
                    <div className="space-y-2">
                        <p className="text-pretty">
                            Compare the hash of your file with its line in{" "}
                            <a
                                href={checksumsUrl(version)}
                                {...NEW_TAB}
                                className="text-accent-text underline underline-offset-4"
                            >
                                SHA256SUMS
                            </a>
                            . They have to match, apart from upper and lower case.
                        </p>
                        <dl className="space-y-1">
                            {HASH_COMMANDS.map(({ platform, command }) => (
                                <div key={platform} className="flex flex-wrap gap-x-3">
                                    <dt className="w-20 text-fg-muted">
                                        {PLATFORM_NAMES[platform]}
                                    </dt>
                                    <dd className="font-mono text-caption">{command}</dd>
                                </div>
                            ))}
                        </dl>
                    </div>
                    <div className="space-y-2">
                        <p className="text-pretty">
                            That does not help if someone changed the release itself. The
                            attestation does, since it proves that our GitHub workflow built the
                            file. It takes the GitHub CLI and a GitHub account.
                        </p>
                        <p className="font-mono text-caption">
                            gh attestation verify &lt;file&gt; --repo esoware/jelly
                        </p>
                    </div>
                </div>
            </section>

            <p className="pt-5 text-center text-fg-muted">
                Older versions are on the{" "}
                <a
                    href={RELEASES_URL}
                    {...NEW_TAB}
                    className="text-accent-text underline underline-offset-4"
                >
                    releases page
                </a>
                .
            </p>
        </div>
    )
}
