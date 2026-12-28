import { useQuery } from "@tanstack/react-query"
import { useState } from "react"

import {
    CreateAddressButton,
    CustomPathDialog,
    DeleteKeyDialog,
    GenerateKeyDialog,
    ImportKeyDialog,
    NewAddressDialog,
    RemoveAddressDialog,
} from "@/features/wallet/address-dialogs.tsx"
import { AddressRows } from "@/features/wallet/address-list.tsx"
import type { AddressDialog } from "@/features/wallet/address-list.tsx"
import { AddressSearchDialog } from "@/features/wallet/address-search.tsx"
import { SignMessageDialog } from "@/features/wallet/sign-message.tsx"
import type { AddressRecord, AssetId, ChainId } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import {
    SCRIPT_LABELS,
    chainMeta,
    chainName,
    describeKeySource,
    examplePath,
    explorerAddressUrl,
    hasScriptChoice,
} from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { NONE, trimmedOrNull } from "@/lib/format.ts"
import { balancesByAddress } from "@/lib/portfolio.ts"
import { addressKeys, addressQueries } from "@/query/address.ts"
import { moneyQueries } from "@/query/money.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txKeys } from "@/query/tx.ts"
import { useHasOwnMoneroSeed } from "@/query/wallet.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Card } from "@/ui/card.tsx"
import { Collapsible, CollapsiblePanel, CollapsibleTrigger } from "@/ui/collapsible.tsx"
import {
    Dialog,
    DialogBody,
    DialogClose,
    DialogDescription,
    DialogFooter,
    DialogHeader,
    DialogPopup,
    DialogTitle,
    useDialogPayload,
} from "@/ui/dialog.tsx"
import type { DialogPayload, DialogStateProps } from "@/ui/dialog.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { Menu, MenuGroup, MenuItem, MenuPopup, MenuTrigger } from "@/ui/menu.tsx"
import { Panel, PanelBody, PanelHeader } from "@/ui/panel.tsx"
import { SectionHeader } from "@/ui/section-header.tsx"
import { ControlNotice, ExplorerActions } from "@/widgets/address.tsx"
import { DetailList, MonoWithCopy } from "@/widgets/copyable.tsx"
import type { DetailRow } from "@/widgets/copyable.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"
import { SecretRevealDialog } from "@/widgets/secret-reveal.tsx"

interface AddAddressMenuProps {
    chain: ChainId
    onOpen: (dialog: AddressDialog) => void
}

function AddAddressMenu({ chain, onOpen }: AddAddressMenuProps) {
    const { hasSubaddresses, canHoldStandaloneKeys } = chainMeta(chain)
    return (
        <Menu>
            <MenuTrigger render={<Button variant="ghost" size="icon-sm" />}>
                <Icon name="add" />
            </MenuTrigger>
            <MenuPopup align="end">
                <MenuGroup label={hasSubaddresses ? "From your account" : "From seed phrase"}>
                    <MenuItem
                        onClick={() => {
                            onOpen({ kind: "new" })
                        }}
                    >
                        <Icon name="add" />
                        {hasSubaddresses ? "New subaddress..." : "New address..."}
                    </MenuItem>
                    {hasSubaddresses ? null : (
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "path" })
                            }}
                        >
                            <Icon name="phrase" />
                            Address at a custom path...
                        </MenuItem>
                    )}
                    {hasSubaddresses ? null : (
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "search" })
                            }}
                        >
                            <Icon name="search" />
                            Find used addresses...
                        </MenuItem>
                    )}
                </MenuGroup>

                {canHoldStandaloneKeys ? (
                    <MenuGroup label="Standalone key">
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "generate" })
                            }}
                        >
                            <Icon name="key" />
                            Generate key...
                        </MenuItem>
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "import" })
                            }}
                        >
                            <Icon name="entropy" />
                            Import key...
                        </MenuItem>
                    </MenuGroup>
                ) : null}
            </MenuPopup>
        </Menu>
    )
}

const UNSUPPORTED_ACCOUNT_KEY =
    "This address has no account key. Account keys are unavailable for Solana, TON, Monero, standalone keys, and paths without a hardened account prefix."

const ACCOUNT_KEY_CAVEAT =
    "An account key reveals all addresses derived from it. Share it only with people or services you trust. Together with the private key of any one address, it can spend from every address in this account."

const TAPROOT_DESCRIPTOR_PREFIX = "tr("

interface XpubCardProps {
    addressId: number
    derivedPath: string | null
}

function XpubCard({ addressId, derivedPath }: XpubCardProps) {
    const [shouldFetchXpub, setShouldFetchXpub] = useState(false)
    const [path, setPath] = useState("")
    const [lookupPath, setLookupPath] = useState<string | null>(null)

    const xpub = useQuery(addressQueries.xpubFor(shouldFetchXpub ? addressId : null))
    const lookup = useQuery(addressQueries.xpubAt(lookupPath))
    const trimmedPath = trimmedOrNull(path)

    const xpubValue = xpub.data ?? null
    const isUnsupported = xpub.isSuccess && xpubValue === null

    return (
        <Card className="space-y-2 p-3">
            <SectionHeader
                level="subsection"
                title="Account key"
                description="Use this public key to watch the account in another wallet without its private keys."
                actions={
                    <Button
                        size="sm"
                        variant="secondary"
                        isLoading={xpub.isFetching}
                        onClick={() => {
                            if (shouldFetchXpub) {
                                void xpub.refetch()
                            } else {
                                setShouldFetchXpub(true)
                            }
                        }}
                    >
                        Fetch
                    </Button>
                }
            />

            {xpubValue === null ? null : (
                <div className="rounded-md bg-surface p-2">
                    <MonoWithCopy value={xpubValue} />
                </div>
            )}

            {xpubValue?.startsWith(TAPROOT_DESCRIPTOR_PREFIX) === true ? (
                <p className="text-caption text-fg-muted">
                    Import this descriptor in a wallet that supports taproot.
                </p>
            ) : null}

            {isUnsupported ? (
                <p className="text-caption text-fg-muted">{UNSUPPORTED_ACCOUNT_KEY}</p>
            ) : null}
            {xpub.error === null ? null : (
                <Callout tone="danger" heading="Could not fetch the public key">
                    {describeFailure(xpub.error)}
                </Callout>
            )}

            {derivedPath === null ? null : (
                <Collapsible>
                    <CollapsibleTrigger>Fetch an xpub at any path</CollapsibleTrigger>
                    <CollapsiblePanel className="space-y-2 pt-2">
                        <div className="flex gap-2">
                            <Input
                                isMono
                                size="sm"
                                autoComplete="off"
                                placeholder={derivedPath}
                                value={path}
                                onChange={(e) => {
                                    setPath(e.target.value)
                                }}
                            />
                            <Button
                                size="sm"
                                variant="secondary"
                                isLoading={lookup.isFetching}
                                onClick={() => {
                                    if (trimmedPath !== null && trimmedPath === lookupPath) {
                                        void lookup.refetch()
                                    } else {
                                        setLookupPath(trimmedPath)
                                    }
                                }}
                            >
                                Fetch
                            </Button>
                        </div>

                        {lookup.data === undefined ? null : (
                            <div className="rounded-md bg-surface p-2">
                                <MonoWithCopy value={lookup.data} />
                            </div>
                        )}
                        {lookup.error === null ? null : (
                            <Callout tone="danger" heading="Could not fetch the public key">
                                {describeFailure(lookup.error)}
                            </Callout>
                        )}
                    </CollapsiblePanel>
                </Collapsible>
            )}

            <p className="text-caption text-fg-faint">{ACCOUNT_KEY_CAVEAT}</p>
        </Card>
    )
}

function keySourceText(address: AddressRecord, hasOwnMoneroSeed: boolean): string {
    const source = describeKeySource(address.source)
    if (address.source.kind !== "subaddress") {
        return source
    }
    return hasOwnMoneroSeed
        ? `Imported Monero account, ${source}`
        : `${examplePath(address.chain)} (SLIP-10 ed25519), ${source}`
}

interface AddressDetailsProps {
    address: AddressRecord
}

function AddressDetails({ address }: AddressDetailsProps) {
    const hasOwnMoneroSeed = useHasOwnMoneroSeed()
    const explorer = explorerAddressUrl(address.chain, address.address)
    const derivedPath = address.source.kind === "derived" ? address.source.path : null
    const items: readonly DetailRow[] = [
        { label: "Chain", value: chainName(address.chain) },
        { label: "Key source", value: keySourceText(address, hasOwnMoneroSeed) },
        ...(address.scriptKind === null || !hasScriptChoice(address.chain)
            ? []
            : [{ label: "Address type", value: SCRIPT_LABELS[address.scriptKind] }]),
        {
            label: "Derivation index",
            value: address.derivationIndex === null ? NONE : String(address.derivationIndex),
        },
        { label: "Label", value: address.label ?? NONE },
    ]

    return (
        <>
            <DetailList items={items} />
            {address.chain === "monero" ? (
                <p className="text-caption text-fg-muted">
                    {hasOwnMoneroSeed
                        ? "Your seed phrase does not restore this account. Export its 25-word seed in Security settings."
                        : "Most other wallets open a different Monero account from your seed phrase. They need the 25-word Monero seed, which you can export in Security settings."}
                </p>
            ) : null}
            {explorer === null ? null : (
                <div className="flex gap-2">
                    <ExplorerActions
                        url={explorer}
                        onOpen={() => ipc.openAddressExplorer(address.chain, address.address)}
                    />
                </div>
            )}
            <XpubCard addressId={address.id} derivedPath={derivedPath} />
        </>
    )
}

interface AddressDetailsDialogProps extends DialogStateProps {
    address: AddressRecord
}

function AddressDetailsDialog({ address, ...dialog }: AddressDetailsDialogProps) {
    return (
        <Dialog {...dialog}>
            <DialogPopup size="lg">
                <DialogHeader>
                    <DialogTitle>Address details</DialogTitle>
                    <DialogDescription render={<div />}>
                        <MonoWithCopy value={address.address} />
                    </DialogDescription>
                </DialogHeader>

                <DialogBody>
                    <AddressDetails address={address} />
                </DialogBody>

                <DialogFooter>
                    <DialogClose render={<Button variant="secondary" />}>Close</DialogClose>
                </DialogFooter>
            </DialogPopup>
        </Dialog>
    )
}

const EXPORT_WARNING =
    "Anyone with this private key can spend the funds at this address. Keep it private."

const ACCOUNT_WARNING =
    "Together with the account key, this private key can spend from every address in this account."

function exportWarning(row: AddressRecord | undefined): string {
    return row?.source.kind === "derived" && chainMeta(row.chain).hasAccountKey
        ? `${EXPORT_WARNING} ${ACCOUNT_WARNING}`
        : EXPORT_WARNING
}

interface ExportedKeyDetailsProps {
    row: AddressRecord
}

function ExportedKeyDetails({ row }: ExportedKeyDetailsProps) {
    if (row.scriptKind === null || !hasScriptChoice(row.chain)) {
        return null
    }
    return (
        <>
            <DetailList
                items={[
                    { label: "Address", value: row.address },
                    { label: "Address type", value: SCRIPT_LABELS[row.scriptKind] },
                ]}
            />
            <p className="text-caption text-fg-muted">
                Choose this address type when you import the key.
            </p>
        </>
    )
}

interface AddressDialogsProps {
    chain: ChainId
    rows: readonly AddressRecord[]
    dialog: DialogPayload<AddressDialog>
}

function AddressDialogs({ chain, rows, dialog }: AddressDialogsProps) {
    switch (dialog.payload?.kind) {
        case "new": {
            return <NewAddressDialog {...dialog.props} chain={chain} />
        }
        case "path": {
            return <CustomPathDialog {...dialog.props} chain={chain} />
        }
        case "generate": {
            return <GenerateKeyDialog {...dialog.props} chain={chain} />
        }
        case "import": {
            return <ImportKeyDialog {...dialog.props} chain={chain} />
        }
        case "search": {
            return <AddressSearchDialog {...dialog.props} chains={[chain]} />
        }
        case "details": {
            const { addressId } = dialog.payload
            const address = rows.find((entry) => entry.id === addressId)
            return address === undefined ? null : (
                <AddressDetailsDialog {...dialog.props} address={address} />
            )
        }
        case "sign": {
            const { addressId } = dialog.payload
            const row = rows.find((entry) => entry.id === addressId)
            return row === undefined ? null : <SignMessageDialog {...dialog.props} row={row} />
        }
        case "export": {
            const { addressId } = dialog.payload
            const row = rows.find((entry) => entry.id === addressId)
            return (
                <SecretRevealDialog
                    {...dialog.props}
                    title="Export private key"
                    warning={exportWarning(row)}
                    details={row === undefined ? null : <ExportedKeyDetails row={row} />}
                    fetchSecret={(password) => ipc.exportPrivateKey(addressId, password)}
                />
            )
        }
        case "remove": {
            const { addressId } = dialog.payload
            const row = rows.find((entry) => entry.id === addressId)
            return row === undefined ? null : <RemoveAddressDialog {...dialog.props} row={row} />
        }
        case "delete-key": {
            return (
                <DeleteKeyDialog
                    {...dialog.props}
                    rows={rows}
                    addressId={dialog.payload.addressId}
                />
            )
        }
        case undefined: {
            return null
        }
    }
}

const SKELETON_ROWS = 4

interface LabelChange {
    addressId: number
    label: string | null
}

interface AddressesPanelProps {
    chain: ChainId
    asset: AssetId
}

export function AddressesPanel({ chain, asset }: AddressesPanelProps) {
    const addresses = useQuery(addressQueries.list(chain))
    const balances = useQuery(moneyQueries.balances())
    const setLabel = useIpcMutation<null, LabelChange>({
        mutationFn: (variables) => ipc.setAddressLabel(variables.addressId, variables.label),
        errorTitle: "Could not save the label",
        invalidates: [addressKeys.root, txKeys.root],
        optimistic: (client, variables) => {
            client.setQueryData(addressQueries.list(chain).queryKey, (current) =>
                current?.map((row) =>
                    row.id === variables.addressId ? { ...row, label: variables.label } : row,
                ),
            )
        },
    })
    const dialog = useDialogPayload<AddressDialog>()
    const [scrollArea, setScrollArea] = useState<HTMLDivElement | null>(null)
    const rows = addresses.data ?? []

    function handleRename(row: AddressRecord, draft: string): void {
        const label = trimmedOrNull(draft)
        if (label === row.label) {
            return
        }
        setLabel.mutate({ addressId: row.id, label })
    }

    return (
        <Panel className="flex-1">
            <PanelHeader
                title="Addresses"
                count={rows.length}
                actions={
                    <AddAddressMenu
                        chain={chain}
                        onOpen={(next) => {
                            dialog.show(next)
                        }}
                    />
                }
            />

            <div className="flex shrink-0 flex-col gap-2 px-2 pb-2 empty:hidden">
                <ControlNotice rows={rows} />
            </div>

            <PanelBody ref={setScrollArea}>
                <ListStatus
                    state={addresses}
                    isEmpty={rows.length === 0}
                    errorTitle="Could not load the addresses"
                    emptyTitle="No addresses yet"
                    emptyDescription={
                        chainMeta(chain).canHoldStandaloneKeys
                            ? "Derive one from your seed phrase, or add a standalone key."
                            : "Create one to receive on this chain."
                    }
                    emptyAction={
                        <div className="flex flex-col items-center gap-2">
                            <CreateAddressButton chain={chain} />
                            {chainMeta(chain).hasSubaddresses ? null : (
                                <Button
                                    size="sm"
                                    variant="ghost"
                                    onClick={() => {
                                        dialog.show({ kind: "search" })
                                    }}
                                >
                                    <Icon name="search" />
                                    Find used addresses...
                                </Button>
                            )}
                        </div>
                    }
                    skeletonRowCount={SKELETON_ROWS}
                    isCompact
                >
                    <AddressRows
                        rows={rows}
                        balances={balancesByAddress(balances.data ?? [], asset)}
                        scrollElement={scrollArea}
                        onRename={handleRename}
                        onOpen={(next) => {
                            dialog.show(next)
                        }}
                    />
                </ListStatus>
            </PanelBody>

            <AddressDialogs key={dialog.key} chain={chain} rows={rows} dialog={dialog} />
        </Panel>
    )
}
