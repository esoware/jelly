import { Suspense, lazy, useState } from "react"

import { appendClassName } from "@/lib/class-name.ts"
import { DAY_YEAR_FORMAT } from "@/lib/format.ts"
import { Icon } from "@/ui/icon.tsx"
import { InputButton } from "@/ui/input.tsx"
import { Popover, PopoverPopup, PopoverTrigger } from "@/ui/popover.tsx"
import { POPUP_TRIGGER_CLASSES } from "@/ui/popup.tsx"

const Calendar = lazy(async () => {
    const calendar = await import("@/ui/calendar.tsx")
    return { default: calendar.Calendar }
})

interface DatePickerProps {
    value: Date | null
    onValueChange: (value: Date | null) => void
    size?: "sm" | "md" | undefined
    className?: string | undefined
}

export function DatePicker({ value, onValueChange, size = "md", className }: DatePickerProps) {
    const [isOpen, setIsOpen] = useState(false)

    return (
        <div className={appendClassName("relative w-full", className)}>
            <Popover open={isOpen} onOpenChange={setIsOpen}>
                <PopoverTrigger
                    data-placeholder={value === null ? "" : undefined}
                    className={appendClassName(
                        `${POPUP_TRIGGER_CLASSES} ${size === "sm" ? "h-control-sm" : "h-control-md"}`,
                        "w-full",
                    )}
                >
                    {value === null ? "Pick a date" : DAY_YEAR_FORMAT.format(value)}
                    {value === null ? (
                        <Icon name="calendar" className="size-icon-md shrink-0 text-fg-faint" />
                    ) : null}
                </PopoverTrigger>
                <PopoverPopup align="start" initialFocus={false}>
                    <Suspense fallback={<div className="h-62 w-56" />}>
                        <Calendar
                            value={value}
                            onValueChange={(next) => {
                                onValueChange(next)
                                setIsOpen(false)
                            }}
                        />
                    </Suspense>
                </PopoverPopup>
            </Popover>
            {value === null ? null : (
                <span className="absolute inset-y-0 right-0.75 flex items-center">
                    <InputButton
                        onClick={() => {
                            onValueChange(null)
                        }}
                    >
                        <Icon name="close" />
                    </InputButton>
                </span>
            )}
        </div>
    )
}
