import { useEffect, useState } from "react"

import { RELEASES_URL } from "@/lib/site.ts"
import type { Architecture, Platform } from "@/lib/system.ts"

const LATEST_RELEASE_URL = "https://api.github.com/repos/esoware/jelly/releases/latest"

const TAG_PATTERN = /^v(?<version>\d+\.\d+\.\d+)$/u

interface Build {
    architecture: Architecture
    name: string
    detail: string
    fileName: (version: string) => string
}

export const BUILDS: Readonly<Record<Platform, readonly Build[]>> = {
    windows: [
        {
            architecture: "x64",
            name: "Intel or AMD",
            detail: "exe",
            fileName: (version) => `Jelly_${version}_x64.exe`,
        },
        {
            architecture: "arm64",
            name: "ARM",
            detail: "exe",
            fileName: (version) => `Jelly_${version}_arm64.exe`,
        },
    ],
    macos: [
        {
            architecture: "arm64",
            name: "Apple silicon",
            detail: "dmg",
            fileName: (version) => `Jelly_${version}_aarch64.dmg`,
        },
        {
            architecture: "x64",
            name: "Intel",
            detail: "dmg",
            fileName: (version) => `Jelly_${version}_x64.dmg`,
        },
    ],
    linux: [
        {
            architecture: "x64",
            name: "Most distributions",
            detail: "AppImage · Intel or AMD",
            fileName: (version) => `Jelly_${version}_amd64.AppImage`,
        },
        {
            architecture: "arm64",
            name: "Most distributions",
            detail: "AppImage · ARM",
            fileName: (version) => `Jelly_${version}_aarch64.AppImage`,
        },
        {
            architecture: "x64",
            name: "Debian and Ubuntu",
            detail: "deb · Intel or AMD",
            fileName: (version) => `Jelly_${version}_amd64.deb`,
        },
        {
            architecture: "arm64",
            name: "Debian and Ubuntu",
            detail: "deb · ARM",
            fileName: (version) => `Jelly_${version}_arm64.deb`,
        },
        {
            architecture: "x64",
            name: "Fedora and openSUSE",
            detail: "rpm · Intel or AMD",
            fileName: (version) => `Jelly-${version}-1.x86_64.rpm`,
        },
        {
            architecture: "arm64",
            name: "Fedora and openSUSE",
            detail: "rpm · ARM",
            fileName: (version) => `Jelly-${version}-1.aarch64.rpm`,
        },
    ],
}

export function downloadUrl(build: Build, version: string | null): string {
    return version === null
        ? `${RELEASES_URL}/latest`
        : `${RELEASES_URL}/download/v${version}/${build.fileName(version)}`
}

export function checksumsUrl(version: string | null): string {
    return version === null
        ? `${RELEASES_URL}/latest/download/SHA256SUMS`
        : `${RELEASES_URL}/download/v${version}/SHA256SUMS`
}

async function fetchLatestVersion(): Promise<string | null> {
    const response = await fetch(LATEST_RELEASE_URL)
    const release: unknown = await response.json()
    if (
        typeof release !== "object" ||
        release === null ||
        !("tag_name" in release) ||
        typeof release.tag_name !== "string"
    ) {
        return null
    }
    return TAG_PATTERN.exec(release.tag_name)?.groups?.["version"] ?? null
}

export function useLatestVersion(): string | null {
    const [version, setVersion] = useState<string | null>(null)

    useEffect(() => {
        async function refresh(): Promise<void> {
            try {
                setVersion(await fetchLatestVersion())
            } catch {}
        }
        void refresh()
    }, [])

    return version
}
