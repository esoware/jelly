import { useEffect, useState } from "react"

export type Platform = "windows" | "macos" | "linux"

export type Architecture = "x64" | "arm64"

interface System {
    platform: Platform
    architecture: Architecture | null
}

export const PLATFORM_NAMES: Readonly<Record<Platform, string>> = {
    windows: "Windows",
    macos: "macOS",
    linux: "Linux",
}

interface UserAgentData {
    getHighEntropyValues: (hints: string[]) => Promise<{ architecture?: string }>
}

declare global {
    interface Navigator {
        readonly userAgentData?: UserAgentData
    }
}

function detectPlatform(): Platform | null {
    const { userAgent, maxTouchPoints } = navigator
    if (/Android|iPhone|iPad|CrOS/u.test(userAgent)) {
        return null
    }
    if (userAgent.includes("Windows")) {
        return "windows"
    }
    if (userAgent.includes("Macintosh")) {
        return maxTouchPoints > 1 ? null : "macos"
    }
    return /Linux|X11/u.test(userAgent) ? "linux" : null
}

async function detectArchitecture(platform: Platform): Promise<Architecture | null> {
    try {
        const hints = await navigator.userAgentData?.getHighEntropyValues(["architecture"])
        if (hints?.architecture === "arm") {
            return "arm64"
        }
        if (hints?.architecture === "x86") {
            return "x64"
        }
    } catch {}
    if (platform === "macos") {
        return null
    }
    return /aarch64|arm64/u.test(navigator.userAgent) ? "arm64" : "x64"
}

export function useSystem(): System | null | undefined {
    const [system, setSystem] = useState<System | null>()

    useEffect(() => {
        async function detect(): Promise<void> {
            const platform = detectPlatform()
            setSystem(
                platform === null
                    ? null
                    : { platform, architecture: await detectArchitecture(platform) },
            )
        }
        void detect()
    }, [])

    return system
}
