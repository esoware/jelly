import { IconArrowDownToLine } from "@jelly/icons"

import { PLATFORM_NAMES, useSystem } from "@/lib/system.ts"
import { RouteButton } from "@/ui/link-button.tsx"
import type { LinkButtonVariant } from "@/ui/link-button.tsx"

interface DownloadButtonProps {
    variant?: LinkButtonVariant | undefined
}

export function DownloadButton({ variant }: DownloadButtonProps) {
    const platform = useSystem()?.platform

    return (
        <RouteButton to="/download/" variant={variant}>
            <IconArrowDownToLine />
            {platform === undefined ? "Download" : `Download for ${PLATFORM_NAMES[platform]}`}
        </RouteButton>
    )
}
