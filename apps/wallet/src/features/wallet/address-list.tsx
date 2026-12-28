import { useVirtualizer } from "@tanstack/react-virtual"
import { useState } from "react"

import type { AddressRecord, BalanceRecord } from "@/ipc/bindings.gen.ts"
import { chainMeta, isStandaloneKey, keyHolders, unlabeledName } from "@/lib/chain.ts"
import { Badge } from "@/ui/badge.tsx"
import { Button } from "@/ui/button.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { Menu, MenuGroup, MenuItem, MenuPopup, MenuTrigger } from "@/ui/menu.tsx"
import { MiddleTruncate } from "@/ui/middle-truncate.tsx"
import { Row, RowActions } from "@/ui/row.tsx"
import { CryptoAmount } from "@/widgets/amounts.tsx"
import { CopyButton } from "@/widgets/copyable.tsx"

export type AddressDialog =
    | { kind: "new" }
    | { kind: "path" }
    | { kind: "generate" }
    | { kind: "import" }
    | { kind: "search" }
    | { kind: "details"; addressId: number }
    | { kind: "sign"; addressId: number }
    | { kind: "export"; addressId: number }
    | { kind: "remove"; addressId: number }
    | { kind: "delete-key"; addressId: number }

interface LabelFieldProps {
    label: string | null
    fallback: string
    onCommit: (draft: string) => void
}

function LabelField({ label, fallback, onCommit }: LabelFieldProps) {
    const [draft, setDraft] = useState<string | null>(null)

    if (draft !== null) {
        return (
            <Input
                autoFocus
                size="sm"
                autoComplete="off"
                placeholder="Label"
                value={draft}
                onChange={(e) => {
                    setDraft(e.target.value)
                }}
                onClick={(e) => {
                    e.stopPropagation()
                }}
                onBlur={() => {
                    setDraft(null)
                    onCommit(draft)
                }}
                onKeyDown={(e) => {
                    if (e.key === "Enter") {
                        e.currentTarget.blur()
                    }
                    if (e.key === "Escape") {
                        setDraft(null)
                    }
                }}
            />
        )
    }

    return (
        <button
            type="button"
            className="max-w-full truncate rounded-sm text-left transition-colors hover:text-fg"
            onClick={(e) => {
                e.stopPropagation()
                setDraft(label ?? "")
            }}
        >
            {label ?? <span className="text-fg-faint">{fallback}</span>}
        </button>
    )
}

interface AddressMenuProps {
    row: AddressRecord
    isKeyShared: boolean
    onOpen: (dialog: AddressDialog) => void
}

function AddressMenu({ row, isKeyShared, onOpen }: AddressMenuProps) {
    const isStandalone = isStandaloneKey(row.source)
    const { hasSubaddresses, canSignMessages } = chainMeta(row.chain)
    return (
        <Menu>
            <MenuTrigger render={<Button variant="ghost" size="icon-xs" />}>
                <Icon name="more" />
            </MenuTrigger>
            <MenuPopup align="end">
                <MenuGroup>
                    <MenuItem
                        onClick={() => {
                            onOpen({ kind: "details", addressId: row.id })
                        }}
                    >
                        <Icon name="info" />
                        Details
                    </MenuItem>
                    {canSignMessages && row.scriptKind !== "p2tr" ? (
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "sign", addressId: row.id })
                            }}
                        >
                            <Icon name="rename" />
                            Sign message...
                        </MenuItem>
                    ) : null}
                    {hasSubaddresses ? null : (
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "export", addressId: row.id })
                            }}
                        >
                            <Icon name="key" />
                            Export private key...
                        </MenuItem>
                    )}
                </MenuGroup>

                <MenuGroup>
                    {!isStandalone || isKeyShared ? (
                        <MenuItem
                            tone="danger"
                            onClick={() => {
                                onOpen({ kind: "remove", addressId: row.id })
                            }}
                        >
                            <Icon name="remove" />
                            Remove...
                        </MenuItem>
                    ) : null}
                    {isStandalone ? (
                        <MenuItem
                            tone="danger"
                            onClick={() => {
                                onOpen({ kind: "delete-key", addressId: row.id })
                            }}
                        >
                            <Icon name="destroy" />
                            Delete key...
                        </MenuItem>
                    ) : null}
                </MenuGroup>
            </MenuPopup>
        </Menu>
    )
}

interface AddressRowProps {
    row: AddressRecord
    balance: BalanceRecord | undefined
    isKeyShared: boolean
    onRename: (draft: string) => void
    onOpen: (dialog: AddressDialog) => void
}

function AddressRow({ row, balance, isKeyShared, onRename, onOpen }: AddressRowProps) {
    return (
        <Row
            onActivate={() => {
                onOpen({ kind: "details", addressId: row.id })
            }}
        >
            <div className="flex min-w-0 flex-1 flex-col">
                <span className="flex min-w-0 items-center gap-2 text-body">
                    <LabelField
                        label={row.label}
                        fallback={unlabeledName(row)}
                        onCommit={onRename}
                    />
                    {isStandaloneKey(row.source) && row.label !== null ? (
                        <Badge>Standalone</Badge>
                    ) : null}
                    {row.control === "sole" ? null : (
                        <Badge>{row.control === "lost" ? "No control" : "Shared control"}</Badge>
                    )}
                    <RowActions>
                        <CopyButton value={row.address} />
                        <AddressMenu row={row} isKeyShared={isKeyShared} onOpen={onOpen} />
                    </RowActions>
                </span>
                <MiddleTruncate
                    value={row.address}
                    className="font-mono text-caption text-fg-muted"
                />
            </div>
            <div className="shrink-0 text-caption text-fg-muted">
                {balance === undefined ? null : (
                    <CryptoAmount amount={balance.amount} asset={balance.asset} isCompact />
                )}
            </div>
        </Row>
    )
}

const ROW_HEIGHT_PX = 52
const OVERSCAN = 8

interface AddressRowsProps {
    rows: readonly AddressRecord[]
    balances: ReadonlyMap<number, BalanceRecord>
    scrollElement: HTMLElement | null
    onRename: (row: AddressRecord, draft: string) => void
    onOpen: (dialog: AddressDialog) => void
}

export function AddressRows({ rows, balances, scrollElement, onRename, onOpen }: AddressRowsProps) {
    // oxlint-disable-next-line react/incompatible-library -- The compiler skips this component, and it only draws the rows in view.
    const virtualizer = useVirtualizer({
        count: rows.length,
        getScrollElement: () => scrollElement,
        estimateSize: () => ROW_HEIGHT_PX,
        getItemKey: (index) => rows[index]?.id ?? index,
        overscan: OVERSCAN,
    })
    const items = virtualizer.getVirtualItems()

    return (
        <div className="relative w-full" style={{ height: virtualizer.getTotalSize() }}>
            <div
                className="absolute top-0 left-0 w-full"
                style={{ transform: `translateY(${String(items[0]?.start ?? 0)}px)` }}
            >
                {items.map((item) => {
                    const row = rows[item.index]
                    return row === undefined ? null : (
                        <div
                            key={item.key}
                            data-index={item.index}
                            ref={virtualizer.measureElement}
                        >
                            <AddressRow
                                row={row}
                                balance={balances.get(row.id)}
                                isKeyShared={keyHolders(rows, row).length > 1}
                                onRename={(draft) => {
                                    onRename(row, draft)
                                }}
                                onOpen={onOpen}
                            />
                        </div>
                    )
                })}
            </div>
        </div>
    )
}
