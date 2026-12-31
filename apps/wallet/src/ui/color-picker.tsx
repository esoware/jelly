import { Suspense, lazy } from "react"
import type { ReactNode } from "react"

import { POPUP_TRIGGER_CLASSES } from "@/ui/popup.tsx"

const TRIGGER_CLASSES = `${POPUP_TRIGGER_CLASSES} h-control-md`

const ColorPopover = lazy(async () => {
    const popover = await import("@/ui/color-popover.tsx")
    return { default: popover.ColorPopover }
})

interface ColorPickerProps {
    value: string
    onValueChange: (value: string) => void
    attachment: ReactNode
}

export function ColorPicker({ value, onValueChange, attachment }: ColorPickerProps) {
    const label = (
        <>
            <span className="flex shrink-0 items-center">{attachment}</span>
            <span className="font-mono">{value}</span>
        </>
    )
    return (
        <Suspense fallback={<span className={TRIGGER_CLASSES}>{label}</span>}>
            <ColorPopover
                value={value}
                onValueChange={onValueChange}
                triggerClassName={TRIGGER_CLASSES}
            >
                {label}
            </ColorPopover>
        </Suspense>
    )
}
