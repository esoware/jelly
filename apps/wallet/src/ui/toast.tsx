import { Toast } from "@base-ui/react/toast"
import type { ReactNode } from "react"

import { frost } from "@/ui/frost.ts"
import { Icon } from "@/ui/icon.tsx"
import type { IconName } from "@/ui/icon.tsx"

import "@/ui/toast.css"

const TOAST_LIMIT = 3

const SUCCESS_TIMEOUT_MS = 4000
const WARNING_TIMEOUT_MS = 6000
const FAILURE_TIMEOUT_MS = 8000

const GLYPHS = new Map<string | undefined, IconName>([
    ["success", "success"],
    ["warning", "warning"],
    ["error", "failure"],
])

const toastManager = Toast.createToastManager()

export const notify = {
    success: (title: string, description?: string): void => {
        toastManager.add({ title, description, type: "success", timeout: SUCCESS_TIMEOUT_MS })
    },

    warning: (title: string, description?: string): void => {
        toastManager.add({ title, description, type: "warning", timeout: WARNING_TIMEOUT_MS })
    },

    failure: (title: string, description: string): void => {
        toastManager.add({ title, description, type: "error", timeout: FAILURE_TIMEOUT_MS })
    },
}

function ToastViewport() {
    const { toasts, close } = Toast.useToastManager()
    const frontmost = toasts.find(
        (toast) => toast.transitionStatus !== "ending" && toast.limited !== true,
    )
    return (
        <Toast.Portal>
            <Toast.Viewport className="fixed right-3 bottom-3 z-10 w-80 outline-none">
                {toasts.map((toast) => (
                    <Toast.Root
                        key={toast.id}
                        ref={frost}
                        toast={toast}
                        className="toast-root absolute right-0 bottom-0 z-[calc(1000-var(--toast-index))] h-(--stack-height) w-full origin-bottom rounded-lg overlay-sm bg-clip-padding duration-base ease-enter after:absolute after:inset-x-0 after:top-full after:h-[calc(var(--stack-gap)+1px)] data-expanded:h-(--toast-height)"
                        onClick={(event) => {
                            if (frontmost !== undefined && toast.transitionStatus !== "ending") {
                                close(
                                    Object.hasOwn(event.currentTarget.dataset, "expanded")
                                        ? toast.id
                                        : frontmost.id,
                                )
                            }
                        }}
                    >
                        <Toast.Content className="flex gap-2 p-3 transition-opacity data-behind:not-data-expanded:pointer-events-none data-behind:not-data-expanded:opacity-0">
                            <span className="flex h-lh shrink-0 items-center text-title text-fg-muted">
                                <Icon
                                    name={GLYPHS.get(toast.type) ?? "info"}
                                    className="size-icon-md"
                                />
                            </span>
                            <div className="flex min-w-0 flex-1 flex-col">
                                <Toast.Title className="text-title font-medium" />
                                <Toast.Description className="text-body text-fg-muted" />
                            </div>
                        </Toast.Content>
                    </Toast.Root>
                ))}
            </Toast.Viewport>
        </Toast.Portal>
    )
}

interface ToastProviderProps {
    children: ReactNode
}

export function ToastProvider({ children }: ToastProviderProps) {
    return (
        <Toast.Provider toastManager={toastManager} limit={TOAST_LIMIT}>
            {children}
            <ToastViewport />
        </Toast.Provider>
    )
}
