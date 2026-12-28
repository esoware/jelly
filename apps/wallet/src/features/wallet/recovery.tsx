import { useQuery } from "@tanstack/react-query"
import { useState } from "react"

import {
    ADDRESS_CHANGE_KEYS,
    DELETE_PHRASE,
    ScriptKindSelect,
} from "@/features/wallet/address-dialogs.tsx"
import type { AddressRecord, ChainId, ScriptKind, UnlistedKey } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { chainName, explorerAddressUrl } from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { addressQueries } from "@/query/address.ts"
import { chainQueries } from "@/query/chain.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Card } from "@/ui/card.tsx"
import {
    Dialog,
    DialogBody,
    DialogDescription,
    DialogHeader,
    DialogPopup,
    DialogTitle,
    FormDialog,
    useDialogPayload,
} from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { EmptyState } from "@/ui/empty-state.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { ExplorerActions } from "@/widgets/address.tsx"
import { MonoWithCopy } from "@/widgets/copyable.tsx"
import { TypedConfirmDialog } from "@/widgets/dialogs.tsx"
import { ChainLogo } from "@/widgets/logos.tsx"

interface DeleteKeyDialogProps extends DialogStateProps {
    vaultEntry: string
}

function DeleteUnlistedKeyDialog({ vaultEntry, ...dialog }: DeleteKeyDialogProps) {
    const deleteKey = useIpcMutation<null, { password: string; confirmation: string }>({
        mutationFn: (variables) =>
            ipc.deleteUnlistedKey(vaultEntry, variables.password, variables.confirmation),
        invalidates: ADDRESS_CHANGE_KEYS,
        shouldRefreshOnError: true,
        errorTitle: null,
        successToast: "Key deleted",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    return (
        <TypedConfirmDialog
            {...dialog}
            title="Delete key"
            description="This deletes a private key that may be the only copy. The seed phrase cannot restore it, and money on its addresses is lost with it. To keep a copy, choose a chain for the key first, then export it from its address."
            confirmationText={DELETE_PHRASE}
            confirmLabel="Delete key"
            isPasswordRequired
            isBusy={deleteKey.isPending}
            errorTitle="Could not delete the key"
            errorMessage={deleteKey.error === null ? null : describeFailure(deleteKey.error)}
            onConfirm={(confirmation, password) => {
                deleteKey.mutate({ password, confirmation })
            }}
        />
    )
}

interface UnlistedKeyCardProps {
    position: number
    unlisted: UnlistedKey
    onDelete: () => void
}

function UnlistedKeyCard({ position, unlisted, onDelete }: UnlistedKeyCardProps) {
    const [chain, setChain] = useState<ChainId | null>(null)
    const [script, setScript] = useState<ScriptKind | null>(null)
    const enabledChains = useQuery(chainQueries.enabled())
    const isOff =
        chain !== null && enabledChains.data !== undefined && !enabledChains.data.includes(chain)

    const adopt = useIpcMutation<null, ChainId>({
        mutationFn: (chosen) => ipc.adoptKey(unlisted.vaultEntry, chosen, script, null),
        invalidates: ADDRESS_CHANGE_KEYS,
        shouldRefreshOnError: true,
        errorTitle: "Could not add the key's address",
        successToast: (_outcome, chosen) => `Address added on ${chainName(chosen)}`,
    })

    return (
        <Card className="space-y-3 p-3">
            <Field
                label={`Standalone key ${String(position)}`}
                hint={
                    isOff
                        ? `${chainName(chain)} is switched off. Turn it on under Chains in Settings to see the address.`
                        : undefined
                }
            >
                <div className="flex items-center gap-2">
                    <Select<ChainId | "">
                        value={chain ?? ""}
                        onValueChange={(next) => {
                            setChain(next === "" ? null : next)
                            setScript(null)
                        }}
                    >
                        <SelectTrigger className="min-w-0 flex-1">
                            {chain === null ? (
                                "Choose a chain"
                            ) : (
                                <>
                                    <ChainLogo chain={chain} />
                                    {chainName(chain)}
                                </>
                            )}
                        </SelectTrigger>
                        <SelectPopup>
                            {unlisted.chains.map((option) => (
                                <SelectItem key={option} value={option}>
                                    <ChainLogo chain={option} />
                                    {chainName(option)}
                                </SelectItem>
                            ))}
                        </SelectPopup>
                    </Select>
                    <Button
                        isLoading={adopt.isPending}
                        disabled={chain === null}
                        onClick={() => {
                            if (chain !== null) {
                                adopt.mutate(chain)
                            }
                        }}
                    >
                        Add address
                    </Button>
                    <Button
                        variant="ghost-danger"
                        size="icon-sm"
                        disabled={adopt.isPending}
                        onClick={onDelete}
                    >
                        <Icon name="destroy" />
                    </Button>
                </div>
            </Field>
            {chain === null ? null : (
                <ScriptKindSelect chain={chain} value={script} onValueChange={setScript} />
            )}
        </Card>
    )
}

interface UnlistedKeysDialogProps extends DialogStateProps {
    unlistedKeys: readonly UnlistedKey[]
}

function UnlistedKeysDialog({ unlistedKeys, ...dialog }: UnlistedKeysDialogProps) {
    const deleteDialog = useDialogPayload<string>()

    return (
        <Dialog {...dialog}>
            <DialogPopup>
                <DialogHeader>
                    <DialogTitle>Standalone keys without an address</DialogTitle>
                    <DialogDescription>
                        These private keys are safe in this wallet, but nothing says which chain
                        each one was used on. Choose it, and Jelly adds the address again. If you
                        choose the wrong chain, export the key from there and import it on the right
                        one.
                    </DialogDescription>
                </DialogHeader>
                <DialogBody hasFooter={false}>
                    {unlistedKeys.length === 0 ? (
                        <EmptyState isCompact title="Every key has an address" />
                    ) : (
                        unlistedKeys.map((unlisted, i) => (
                            <UnlistedKeyCard
                                key={unlisted.vaultEntry}
                                position={i + 1}
                                unlisted={unlisted}
                                onDelete={() => {
                                    deleteDialog.show(unlisted.vaultEntry)
                                }}
                            />
                        ))
                    )}
                </DialogBody>
            </DialogPopup>

            {deleteDialog.payload === null ? null : (
                <DeleteUnlistedKeyDialog
                    key={deleteDialog.key}
                    {...deleteDialog.props}
                    vaultEntry={deleteDialog.payload}
                />
            )}
        </Dialog>
    )
}

interface RemoveEntryDialogProps extends DialogStateProps {
    row: AddressRecord
}

function RemoveEntryDialog({ row, ...dialog }: RemoveEntryDialogProps) {
    const remove = useIpcMutation<null>({
        mutationFn: () => ipc.deleteAddress(row.id),
        invalidates: ADDRESS_CHANGE_KEYS,
        errorTitle: null,
        successToast: "Address removed from the list",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    return (
        <FormDialog
            {...dialog}
            size="sm"
            title="Remove address from the list"
            submitLabel="Remove"
            isDestructive
            isBusy={remove.isPending}
            failure={
                remove.error === null
                    ? null
                    : {
                          title: "Could not remove the address",
                          message: describeFailure(remove.error),
                      }
            }
            onSubmit={() => {
                remove.mutate()
            }}
        >
            <MonoWithCopy value={row.address} />
            <p className="text-body text-fg-muted">
                This removes the entry and its activity. It deletes no key, because this wallet has
                none for the address. Copy the address first if it may hold money.
            </p>
        </FormDialog>
    )
}

interface MismatchedAddressesDialogProps extends DialogStateProps {
    rows: readonly AddressRecord[]
}

function MismatchedAddressesDialog({ rows, ...dialog }: MismatchedAddressesDialogProps) {
    const removeDialog = useDialogPayload<AddressRecord>()

    return (
        <Dialog {...dialog}>
            <DialogPopup>
                <DialogHeader>
                    <DialogTitle>Addresses without a key</DialogTitle>
                    <DialogDescription>
                        No key in this wallet belongs to these addresses, so Jelly cannot spend from
                        them. Their entries may be damaged, or come from another wallet. Do not send
                        money to them.
                    </DialogDescription>
                </DialogHeader>
                <DialogBody hasFooter={false}>
                    {rows.length === 0 ? (
                        <EmptyState isCompact title="Every address has a key" />
                    ) : (
                        <>
                            <p className="text-caption text-fg-muted">
                                If one of them holds money, you need the seed phrase or the private
                                key it was made from. Restore or import that before you remove the
                                entry.
                            </p>
                            {rows.map((row) => {
                                const explorer = explorerAddressUrl(row.chain, row.address)
                                return (
                                    <Card key={row.id} className="space-y-2 p-3">
                                        <span className="flex items-center gap-2 text-body font-medium">
                                            <ChainLogo chain={row.chain} />
                                            {chainName(row.chain)}
                                            {row.label === null ? null : (
                                                <span className="min-w-0 truncate text-fg-muted">
                                                    {row.label}
                                                </span>
                                            )}
                                        </span>
                                        <MonoWithCopy value={row.address} />
                                        <div className="flex flex-wrap gap-2">
                                            {explorer === null ? null : (
                                                <ExplorerActions
                                                    url={explorer}
                                                    onOpen={() =>
                                                        ipc.openAddressExplorer(
                                                            row.chain,
                                                            row.address,
                                                        )
                                                    }
                                                />
                                            )}
                                            <Button
                                                variant="ghost-danger"
                                                size="sm"
                                                onClick={() => {
                                                    removeDialog.show(row)
                                                }}
                                            >
                                                <Icon name="remove" />
                                                Remove...
                                            </Button>
                                        </div>
                                    </Card>
                                )
                            })}
                        </>
                    )}
                </DialogBody>
            </DialogPopup>

            {removeDialog.payload === null ? null : (
                <RemoveEntryDialog
                    key={removeDialog.key}
                    {...removeDialog.props}
                    row={removeDialog.payload}
                />
            )}
        </Dialog>
    )
}

type RecoveryDialog = "keys" | "addresses"

export function RecoveryNotice() {
    const unlistedKeys = useQuery(addressQueries.unlistedKeys()).data ?? []
    const mismatchedRows = useQuery(addressQueries.mismatched()).data ?? []
    const dialog = useDialogPayload<RecoveryDialog>()

    return (
        <>
            {unlistedKeys.length === 0 ? null : (
                <div className="mb-2 flex flex-col gap-2">
                    <Callout tone="warn" heading="Keys without an address">
                        {unlistedKeys.length === 1
                            ? "This wallet holds a standalone key without an address. Choose its chain to see what it holds."
                            : `This wallet holds ${String(unlistedKeys.length)} standalone keys without an address. Choose their chains to see what they hold.`}
                    </Callout>
                    <Button
                        variant="secondary"
                        size="sm"
                        onClick={() => {
                            dialog.show("keys")
                        }}
                    >
                        Choose a chain...
                    </Button>
                </div>
            )}
            {mismatchedRows.length === 0 ? null : (
                <div className="mb-2 flex flex-col gap-2">
                    <Callout tone="danger" heading="Addresses without a key">
                        {`This wallet has no key for ${String(mismatchedRows.length)} of its addresses. Do not send money there.`}
                    </Callout>
                    <Button
                        variant="secondary"
                        size="sm"
                        onClick={() => {
                            dialog.show("addresses")
                        }}
                    >
                        Show them...
                    </Button>
                </div>
            )}
            {dialog.payload === "keys" ? (
                <UnlistedKeysDialog
                    key={dialog.key}
                    {...dialog.props}
                    unlistedKeys={unlistedKeys}
                />
            ) : null}
            {dialog.payload === "addresses" ? (
                <MismatchedAddressesDialog
                    key={dialog.key}
                    {...dialog.props}
                    rows={mismatchedRows}
                />
            ) : null}
        </>
    )
}
