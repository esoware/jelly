import { Menu as BaseMenu } from "@base-ui/react/menu"
import { createContext, use, useRef } from "react"
import type { ComponentProps, ReactNode } from "react"

import { appendClassName } from "@/lib/class-name.ts"
import { Button } from "@/ui/button.tsx"
import { frost } from "@/ui/frost.ts"
import { Icon } from "@/ui/icon.tsx"
import { Input, InputButton } from "@/ui/input.tsx"
import {
    ItemDetails,
    POPUP_CLASSES,
    POPUP_ITEM_CLASSES,
    POPUP_ITEM_LABEL_CLASSES,
    POPUP_ITEM_TONE_CLASSES,
    POPUP_LIST_CLASSES,
    POPUP_SIDE_OFFSET_PX,
} from "@/ui/popup.tsx"

const GROUP_LABEL_CLASSES = "px-2 pt-2 pb-1 text-caption text-fg-faint"

export const Menu = BaseMenu.Root

export const MenuTrigger = BaseMenu.Trigger

interface MenuPopupProps {
    align?: ComponentProps<typeof BaseMenu.Positioner>["align"]
    anchor?: ComponentProps<typeof BaseMenu.Positioner>["anchor"]
    shouldMatchAnchor?: boolean | undefined
    className?: string | undefined
    children: ReactNode
}

export function MenuPopup({
    align,
    anchor,
    shouldMatchAnchor = false,
    className,
    children,
}: MenuPopupProps) {
    return (
        <BaseMenu.Portal>
            <BaseMenu.Positioner
                className="outline-none"
                align={align}
                anchor={anchor}
                sideOffset={POPUP_SIDE_OFFSET_PX}
            >
                <BaseMenu.Popup
                    ref={frost}
                    className={appendClassName(
                        `${POPUP_CLASSES} ${shouldMatchAnchor ? "w-(--anchor-width)" : ""}`,
                        className,
                    )}
                >
                    <div className={POPUP_LIST_CLASSES}>{children}</div>
                </BaseMenu.Popup>
            </BaseMenu.Positioner>
        </BaseMenu.Portal>
    )
}

interface MenuGroupProps {
    label?: string | undefined
    children: ReactNode
}

export function MenuGroup({ label, children }: MenuGroupProps) {
    return (
        <BaseMenu.Group className="not-first:mt-2">
            {label === undefined ? null : (
                <BaseMenu.GroupLabel className={GROUP_LABEL_CLASSES}>{label}</BaseMenu.GroupLabel>
            )}
            {children}
        </BaseMenu.Group>
    )
}

interface MenuItemProps {
    tone?: keyof typeof POPUP_ITEM_TONE_CLASSES | undefined
    shouldStayOpen?: boolean | undefined
    className?: string | undefined
    onClick: () => void
    children: ReactNode
}

export function MenuItem({
    tone = "default",
    shouldStayOpen = false,
    className,
    onClick,
    children,
}: MenuItemProps) {
    return (
        <BaseMenu.Item
            closeOnClick={!shouldStayOpen}
            className={appendClassName(
                `${POPUP_ITEM_CLASSES} ${POPUP_ITEM_TONE_CLASSES[tone]}`,
                className,
            )}
            onClick={onClick}
        >
            {children}
        </BaseMenu.Item>
    )
}

const CheckedValueContext = createContext<string | null>(null)

interface MenuRadioGroupProps<T extends string> {
    label?: string | undefined
    value: T
    onValueChange: (value: T) => void
    children: ReactNode
}

export function MenuRadioGroup<T extends string>({
    label,
    value,
    onValueChange,
    children,
}: MenuRadioGroupProps<T>) {
    return (
        <BaseMenu.RadioGroup
            className="not-first:mt-2"
            value={value}
            onValueChange={(next: T) => {
                onValueChange(next)
            }}
        >
            {label === undefined ? null : (
                <BaseMenu.GroupLabel className={GROUP_LABEL_CLASSES}>{label}</BaseMenu.GroupLabel>
            )}
            <CheckedValueContext value={value}>{children}</CheckedValueContext>
        </BaseMenu.RadioGroup>
    )
}

interface MenuRadioItemProps<T extends string> {
    value: T
    description?: ReactNode | undefined
    badges?: readonly string[] | undefined
    shouldStayOpen?: boolean | undefined
    children: ReactNode
}

export function MenuRadioItem<T extends string>({
    value,
    description,
    badges,
    shouldStayOpen = false,
    children,
}: MenuRadioItemProps<T>) {
    return (
        <BaseMenu.RadioItem
            value={value}
            disabled={value === use(CheckedValueContext)}
            closeOnClick={!shouldStayOpen}
            className={`${POPUP_ITEM_CLASSES} ${POPUP_ITEM_TONE_CLASSES.default}`}
        >
            <span className={POPUP_ITEM_LABEL_CLASSES}>{children}</span>
            <ItemDetails description={description} badges={badges} />
        </BaseMenu.RadioItem>
    )
}

interface MenuPanelProps {
    label: ReactNode
    query: string
    onQueryChange: (query: string) => void
    onBack?: (() => void) | undefined
    onClosed: () => void
    children: ReactNode
}

export function MenuPanel({
    label,
    query,
    onQueryChange,
    onBack,
    onClosed,
    children,
}: MenuPanelProps) {
    const isPinnedRef = useRef(false)

    function pin(): void {
        isPinnedRef.current = true
    }

    return (
        <BaseMenu.FilterProvider
            filter={null}
            value={query}
            onValueChange={(next) => {
                onQueryChange(next)
            }}
        >
            <BaseMenu.SubmenuRoot
                onOpenChange={(isOpen, details) => {
                    if (isOpen) {
                        isPinnedRef.current = false
                        return
                    }
                    const isDrift =
                        details.reason === "trigger-hover" || details.reason === "sibling-open"
                    if (isDrift && isPinnedRef.current) {
                        details.cancel()
                    } else if (details.reason === "escape-key" && onBack !== undefined) {
                        details.cancel()
                        onBack()
                    }
                }}
                onOpenChangeComplete={(isOpen) => {
                    if (!isOpen) {
                        onClosed()
                    }
                }}
            >
                <BaseMenu.SubmenuTrigger
                    className={`${POPUP_ITEM_CLASSES} ${POPUP_ITEM_TONE_CLASSES.default} data-popup-open:bg-hover`}
                    onClick={pin}
                >
                    <span className={POPUP_ITEM_LABEL_CLASSES}>{label}</span>
                    <Icon name="disclosure" />
                </BaseMenu.SubmenuTrigger>
                <BaseMenu.Portal>
                    <BaseMenu.Positioner
                        className="outline-none"
                        sideOffset={POPUP_SIDE_OFFSET_PX * 2}
                    >
                        <BaseMenu.Popup
                            ref={frost}
                            className="flex h-[min(--spacing(120),var(--available-height))] w-100 origin-(--transform-origin) motion-pop flex-col overflow-hidden rounded-lg overlay-sm outline-none app-region-no-drag"
                            onPointerEnter={pin}
                            onFocus={pin}
                        >
                            {children}
                        </BaseMenu.Popup>
                    </BaseMenu.Positioner>
                </BaseMenu.Portal>
            </BaseMenu.SubmenuRoot>
        </BaseMenu.FilterProvider>
    )
}

function takeFocus(node: HTMLElement | null): void {
    node?.focus({ preventScroll: true })
}

interface MenuPanelSearchProps {
    placeholder: string
    query: string
    shouldTakeFocus: boolean
    onClear: () => void
}

export function MenuPanelSearch({
    placeholder,
    query,
    shouldTakeFocus,
    onClear,
}: MenuPanelSearchProps) {
    return (
        <div className="shrink-0 p-2">
            <Input
                render={<BaseMenu.Input ref={shouldTakeFocus ? takeFocus : null} />}
                placeholder={placeholder}
                icon={<Icon name="search" />}
                attachment={
                    query === "" ? null : (
                        <InputButton onClick={onClear}>
                            <Icon name="close" />
                        </InputButton>
                    )
                }
            />
        </div>
    )
}

interface MenuPanelListProps {
    children: ReactNode
}

export function MenuPanelList({ children }: MenuPanelListProps) {
    return (
        <BaseMenu.List className="min-h-0 flex-1 scroll-y-1 pb-1 outline-none">
            {children}
        </BaseMenu.List>
    )
}

interface MenuPanelPageProps {
    title: ReactNode
    footer?: ReactNode | undefined
    onBack: () => void
    onSubmit?: (() => void) | undefined
    children: ReactNode
}

export function MenuPanelPage({ title, footer, onBack, onSubmit, children }: MenuPanelPageProps) {
    return (
        <form
            ref={takeFocus}
            tabIndex={-1}
            className="flex min-h-0 flex-1 flex-col outline-none"
            onSubmit={(e) => {
                e.preventDefault()
                e.stopPropagation()
                onSubmit?.()
            }}
            onKeyDown={(e) => {
                if (e.key !== "Escape") {
                    e.stopPropagation()
                }
            }}
        >
            <div className="flex min-h-12 shrink-0 items-center gap-2 px-2">
                <Button variant="ghost" size="icon-sm" onClick={onBack}>
                    <Icon name="back" />
                </Button>
                {title}
            </div>
            <div className="min-h-0 flex-1 scroll-y-3 space-y-3 py-1">{children}</div>
            {footer === undefined || footer === null ? null : (
                <div className="flex shrink-0 items-center justify-end gap-2 p-3">{footer}</div>
            )}
        </form>
    )
}
