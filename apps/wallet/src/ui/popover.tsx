import { Popover as BasePopover } from "@base-ui/react/popover"
import type { ComponentProps, ReactNode } from "react"

import { appendClassName } from "@/lib/class-name.ts"
import { frost } from "@/ui/frost.ts"
import { POPUP_SIDE_OFFSET_PX, POPUP_SURFACE_CLASSES } from "@/ui/popup.tsx"

export const Popover = BasePopover.Root

export const PopoverTrigger = BasePopover.Trigger

interface PopoverPopupProps {
    align?: ComponentProps<typeof BasePopover.Positioner>["align"]
    initialFocus?: ComponentProps<typeof BasePopover.Popup>["initialFocus"]
    className?: string | undefined
    children: ReactNode
}

export function PopoverPopup({ align, initialFocus, className, children }: PopoverPopupProps) {
    return (
        <BasePopover.Portal>
            <BasePopover.Positioner
                className="outline-none"
                align={align}
                sideOffset={POPUP_SIDE_OFFSET_PX}
            >
                <BasePopover.Popup
                    ref={frost}
                    initialFocus={initialFocus}
                    className={appendClassName(
                        `${POPUP_SURFACE_CLASSES} max-h-(--available-height)`,
                        className,
                    )}
                >
                    <div className="flex min-h-0 flex-col gap-3 overflow-x-hidden overflow-y-auto p-3">
                        {children}
                    </div>
                </BasePopover.Popup>
            </BasePopover.Positioner>
        </BasePopover.Portal>
    )
}
