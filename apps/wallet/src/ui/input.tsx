import { Input as BaseInput } from "@base-ui/react/input"
import { useRef } from "react"
import type { ComponentPropsWithoutRef, ReactElement, ReactNode } from "react"

import { appendClassName } from "@/lib/class-name.ts"
import { Button } from "@/ui/button.tsx"

type InputProps = Omit<ComponentPropsWithoutRef<"input">, "className" | "size" | "color"> & {
    size?: "md" | "sm" | undefined
    render?: ReactElement | undefined
    isMono?: boolean | undefined
    icon?: ReactNode
    attachment?: ReactNode
    prefix?: string | undefined
    suffix?: string | undefined
    className?: string | undefined
}

export function Input({
    className,
    size = "md",
    isMono,
    icon,
    attachment,
    prefix,
    suffix,
    ...props
}: InputProps) {
    const inputRef = useRef<HTMLInputElement>(null)

    return (
        <div
            className={appendClassName(
                `flex w-full min-w-0 items-center rounded-md border border-edge bg-surface outline-2 -outline-offset-1 outline-transparent transition-colors in-data-keyboard-focus:has-[>div>input:focus-visible]:outline-fg-muted has-[>div>input[data-disabled]]:pointer-events-none has-[>div>input[data-disabled]]:opacity-40 has-[>div>input[data-invalid]]:border-danger ${size === "sm" ? "h-control-sm" : "h-control-md"}`,
                className,
            )}
            onPointerDown={(e) => {
                if (e.button === 0 && e.target === e.currentTarget) {
                    e.preventDefault()
                    inputRef.current?.focus()
                }
            }}
        >
            {icon === undefined || icon === null ? null : (
                <span
                    inert
                    className={`pointer-events-none ml-2 flex shrink-0 items-center justify-center text-fg-faint select-none [:where(&>*)]:size-full ${size === "sm" ? "size-icon-sm" : "size-icon-md"}`}
                >
                    {icon}
                </span>
            )}
            {prefix === undefined ? null : (
                <span
                    inert
                    className={`pointer-events-none shrink-0 pl-2 text-body whitespace-pre text-fg-faint select-none ${isMono === true ? "font-mono" : ""}`}
                >
                    {prefix}
                </span>
            )}
            <div className="relative h-full min-w-0 flex-1">
                <BaseInput
                    ref={inputRef}
                    className={`size-full bg-transparent pr-2 text-body text-fg outline-none placeholder:text-fg-faint ${prefix === undefined ? "pl-2" : ""} ${isMono === true ? "font-mono" : ""}`}
                    {...props}
                />
                {suffix === undefined ? null : (
                    <span
                        inert
                        className={`pointer-events-none absolute inset-0 flex items-center overflow-hidden pr-2 text-body whitespace-pre text-fg-faint select-none ${prefix === undefined ? "pl-2" : ""} ${isMono === true ? "font-mono" : ""}`}
                    >
                        <span className="invisible">
                            {props.value === "" ? props.placeholder : props.value}
                        </span>
                        {suffix}
                    </span>
                )}
            </div>
            {attachment === undefined || attachment === null ? null : (
                <span className="flex shrink-0 items-center gap-1 pr-0.75 [:where(&>svg)]:mx-1 [:where(&>svg)]:size-icon-md [:where(&>svg)]:shrink-0">
                    {attachment}
                </span>
            )}
        </div>
    )
}

interface InputButtonProps {
    onClick: () => void
    children: ReactNode
}

export function InputButton({ onClick, children }: InputButtonProps) {
    return (
        <Button
            variant="ghost"
            size="icon-xs"
            tabIndex={-1}
            className="text-fg-faint"
            onMouseDown={(e) => {
                e.preventDefault()
            }}
            onClick={onClick}
        >
            {children}
        </Button>
    )
}
