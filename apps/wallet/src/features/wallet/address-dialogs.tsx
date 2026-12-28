import { useQuery } from "@tanstack/react-query"
import { useState } from "react"

import type { AddressRecord, ChainId, KeySource, ScriptKind } from "@/ipc/bindings.gen.ts"
import { hasCode, ipc } from "@/ipc/client.ts"
import {
    SCRIPT_LABELS,
    chainMeta,
    chainName,
    examplePath,
    hasScriptChoice,
    keyHolders,
} from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { phraseWords, trimmedOrNull } from "@/lib/format.ts"
import { holdsFunds } from "@/lib/portfolio.ts"
import { addressKeys } from "@/query/address.ts"
import { moneyKeys, moneyQueries } from "@/query/money.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txKeys, txQueries } from "@/query/tx.ts"
import { walletKeys } from "@/query/wallet.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import {
    Dialog,
    DialogBody,
    DialogClose,
    DialogDescription,
    DialogFooter,
    DialogHeader,
    DialogPopup,
    DialogTitle,
    FormDialog,
} from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { MiddleTruncate } from "@/ui/middle-truncate.tsx"
import { Mono } from "@/ui/mono.tsx"
import { PasswordInput } from "@/ui/password-input.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { Textarea } from "@/ui/textarea.tsx"
import { DetailList, MonoWithCopy } from "@/widgets/copyable.tsx"
import type { DetailRow } from "@/widgets/copyable.tsx"
import { TypedConfirmDialog } from "@/widgets/dialogs.tsx"
import { useSecretScreen } from "@/widgets/secret-reveal.tsx"

export const ADDRESS_CHANGE_KEYS = [addressKeys.root, moneyKeys.root, txKeys.root, walletKeys.root]

const ADD_FAILURE_TITLE = "Could not add the address"

interface CreateAddressButtonProps {
    chain: ChainId
}

export function CreateAddressButton({ chain }: CreateAddressButtonProps) {
    const add = useIpcMutation<number>({
        mutationFn: () => ipc.addAddress(chain, null, null),
        errorTitle: ADD_FAILURE_TITLE,
        invalidates: ADDRESS_CHANGE_KEYS,
    })
    return (
        <Button
            size="sm"
            variant="secondary"
            isLoading={add.isPending || add.isSuccess}
            onClick={() => {
                add.mutate()
            }}
        >
            <Icon name="add" />
            {chainMeta(chain).hasSubaddresses ? "Create subaddress" : "Create address"}
        </Button>
    )
}

type ScriptChoice = ScriptKind | "default"

const DEFAULT_CHOICE = "default"
const DEFAULT_LABEL = "Chain default"

type TypeSource = "path" | "key"

function defaultLabel(chain: ChainId, typeSource: TypeSource | undefined): string {
    const kind = chainMeta(chain).defaultScript
    if (kind === null) {
        return DEFAULT_LABEL
    }
    return typeSource === undefined || chain === "ton"
        ? `${DEFAULT_LABEL}, ${SCRIPT_LABELS[kind]}`
        : `From the ${typeSource}, otherwise ${SCRIPT_LABELS[kind]}`
}

interface ScriptKindSelectProps {
    chain: ChainId
    typeSource?: TypeSource | undefined
    value: ScriptKind | null
    onValueChange: (value: ScriptKind | null) => void
}

export function ScriptKindSelect({
    chain,
    typeSource,
    value,
    onValueChange,
}: ScriptKindSelectProps) {
    if (!hasScriptChoice(chain)) {
        return null
    }
    const kinds = chainMeta(chain).scriptKinds
    const defaultText = defaultLabel(chain, typeSource)

    return (
        <Field label="Address type">
            <Select<ScriptChoice>
                value={value ?? DEFAULT_CHOICE}
                onValueChange={(next) => {
                    onValueChange(next === DEFAULT_CHOICE ? null : next)
                }}
            >
                <SelectTrigger className="w-full">
                    {value === null ? defaultText : SCRIPT_LABELS[value]}
                </SelectTrigger>
                <SelectPopup>
                    <SelectItem value={DEFAULT_CHOICE}>{defaultText}</SelectItem>
                    {kinds.map((kind) => (
                        <SelectItem key={kind} value={kind}>
                            {SCRIPT_LABELS[kind]}
                        </SelectItem>
                    ))}
                </SelectPopup>
            </Select>
        </Field>
    )
}

interface OptionalLabelFieldProps {
    value: string
    onValueChange: (value: string) => void
}

function OptionalLabelField({ value, onValueChange }: OptionalLabelFieldProps) {
    return (
        <Field label="Optional label">
            <Input
                value={value}
                autoComplete="off"
                onChange={(e) => {
                    onValueChange(e.target.value)
                }}
            />
        </Field>
    )
}

const DERIVED_DESCRIPTION =
    "Derive a new address from your seed phrase, at the lowest unused index."

interface NewAddressDialogProps extends DialogStateProps {
    chain: ChainId
}

export function NewAddressDialog({ chain, ...dialog }: NewAddressDialogProps) {
    const [label, setLabel] = useState("")
    const [script, setScript] = useState<ScriptKind | null>(null)
    const isSubaddress = chainMeta(chain).hasSubaddresses

    const add = useIpcMutation<number>({
        mutationFn: () => ipc.addAddress(chain, script, trimmedOrNull(label)),
        errorTitle: null,
        invalidates: ADDRESS_CHANGE_KEYS,
        successToast: "Address added",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    return (
        <FormDialog
            {...dialog}
            size="sm"
            title={isSubaddress ? "New subaddress" : "New address"}
            description={
                isSubaddress
                    ? `Derive a new subaddress of your ${chainName(chain)} account, at the lowest unused index.`
                    : DERIVED_DESCRIPTION
            }
            submitLabel="Add"
            isBusy={add.isPending}
            failure={
                add.error === null
                    ? null
                    : { title: ADD_FAILURE_TITLE, message: describeFailure(add.error) }
            }
            onSubmit={() => {
                add.mutate()
            }}
        >
            <ScriptKindSelect chain={chain} value={script} onValueChange={setScript} />
            <OptionalLabelField value={label} onValueChange={setLabel} />
        </FormDialog>
    )
}

interface CustomPathDialogProps extends DialogStateProps {
    chain: ChainId
}

export function CustomPathDialog({ chain, ...dialog }: CustomPathDialogProps) {
    const [path, setPath] = useState("")
    const [label, setLabel] = useState("")
    const [script, setScript] = useState<ScriptKind | null>(null)
    const trimmedPath = path.trim()

    const add = useIpcMutation<null>({
        mutationFn: () => ipc.addAddressAt(chain, trimmedPath, script, trimmedOrNull(label)),
        errorTitle: null,
        invalidates: ADDRESS_CHANGE_KEYS,
        successToast: "Address added",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    const isRejected = hasCode(add.error, "invalid_input")
    const message = add.error === null ? null : describeFailure(add.error)
    const example = examplePath(chain)

    return (
        <FormDialog
            {...dialog}
            size="sm"
            title="Address at a custom path"
            submitLabel="Add"
            isSubmitDisabled={trimmedPath === ""}
            isBusy={add.isPending}
            failure={message === null || isRejected ? null : { title: ADD_FAILURE_TITLE, message }}
            onSubmit={() => {
                add.mutate()
            }}
        >
            <Field
                label="Derivation path"
                error={isRejected ? message : null}
                hint={`The default path is ${example}.`}
            >
                <Input
                    isMono
                    value={path}
                    autoComplete="off"
                    placeholder={example}
                    onChange={(e) => {
                        setPath(e.target.value)
                    }}
                />
            </Field>

            <ScriptKindSelect
                chain={chain}
                typeSource="path"
                value={script}
                onValueChange={setScript}
            />

            <OptionalLabelField value={label} onValueChange={setLabel} />
        </FormDialog>
    )
}

const GENERATE_KEY_DESCRIPTION =
    "The key is stored only in this wallet's vault, and your seed phrase cannot restore it. Export it to back it up."

interface GenerateKeyDialogProps extends DialogStateProps {
    chain: ChainId
}

export function GenerateKeyDialog({ chain, ...dialog }: GenerateKeyDialogProps) {
    const [label, setLabel] = useState("")
    const [script, setScript] = useState<ScriptKind | null>(null)

    const generate = useIpcMutation<null>({
        mutationFn: () => ipc.createImportedAddress(chain, script, trimmedOrNull(label)),
        errorTitle: null,
        invalidates: ADDRESS_CHANGE_KEYS,
        successToast: "Key generated",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    return (
        <FormDialog
            {...dialog}
            size="sm"
            title="Generate a standalone key"
            description={GENERATE_KEY_DESCRIPTION}
            submitLabel="Generate"
            isBusy={generate.isPending}
            failure={
                generate.error === null
                    ? null
                    : {
                          title: "Could not generate the key",
                          message: describeFailure(generate.error),
                      }
            }
            onSubmit={() => {
                generate.mutate()
            }}
        >
            <ScriptKindSelect chain={chain} value={script} onValueChange={setScript} />
            <OptionalLabelField value={label} onValueChange={setLabel} />
        </FormDialog>
    )
}

const IMPORT_KEY_DESCRIPTION =
    "Paste a WIF or Electrum export, raw hex, a Solana keypair, or an EVM keystore v3 file."

const TON_DESCRIPTION =
    "Import a 32-byte Ed25519 seed or a native 24-word TON phrase as a V5R1 wallet. For a BIP-39 seed phrase, restore a wallet instead."

const XRP_DESCRIPTION =
    "Import a family seed that starts with s, eight secret numbers, or a 32-byte hex key. Check the address after the import. Some apps make another account from the same secret, and Jelly then opens an empty one."

const IMPORT_DESCRIPTIONS: Partial<Record<ChainId, string>> = {
    ton: TON_DESCRIPTION,
    xrp: XRP_DESCRIPTION,
}

const KEY_ROWS = 4

interface ImportKeyDialogProps extends DialogStateProps {
    chain: ChainId
}

export function ImportKeyDialog({ chain, ...dialog }: ImportKeyDialogProps) {
    const [material, setMaterial] = useState("")
    const [keyPassword, setKeyPassword] = useState("")
    const [label, setLabel] = useState("")
    const [script, setScript] = useState<ScriptKind | null>(null)

    useSecretScreen()

    const trimmedMaterial = material.trim()
    const isKeystore = trimmedMaterial.startsWith("{") && /"[cC]rypto"/u.test(trimmedMaterial)
    const isTonPhrase = chain === "ton" && phraseWords(trimmedMaterial).length > 1
    const hasPasswordField = isKeystore || isTonPhrase

    const importKey = useIpcMutation<null>({
        mutationFn: () =>
            ipc.importPrivateKey(
                chain,
                trimmedMaterial,
                hasPasswordField && keyPassword !== "" ? keyPassword : null,
                script,
                trimmedOrNull(label),
            ),
        errorTitle: null,
        invalidates: ADDRESS_CHANGE_KEYS,
        successToast: "Key imported",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    return (
        <FormDialog
            {...dialog}
            title="Import a private key"
            description={IMPORT_DESCRIPTIONS[chain] ?? IMPORT_KEY_DESCRIPTION}
            submitLabel="Import"
            canCloseOnOutsideClick={false}
            isSubmitDisabled={trimmedMaterial === ""}
            isBusy={importKey.isPending}
            failure={
                importKey.error === null
                    ? null
                    : {
                          title: "Could not import the key",
                          message: describeFailure(importKey.error),
                      }
            }
            onSubmit={() => {
                importKey.mutate()
            }}
        >
            <Field
                label="Private key"
                hint="Close any screen sharing first. Anyone else who has this key can still spend from its address."
            >
                <Textarea
                    rows={KEY_ROWS}
                    autoComplete="off"
                    spellCheck={false}
                    value={material}
                    onChange={(e) => {
                        setMaterial(e.target.value)
                    }}
                />
            </Field>

            {hasPasswordField ? (
                <Field
                    label={isTonPhrase ? "Seed password" : "Key file password"}
                    hint={
                        isTonPhrase
                            ? "Leave blank unless your TON phrase was created with a password."
                            : "Enter the password used to encrypt this key file."
                    }
                >
                    <PasswordInput
                        autoComplete="off"
                        value={keyPassword}
                        onChange={(e) => {
                            setKeyPassword(e.target.value)
                        }}
                    />
                </Field>
            ) : null}

            <ScriptKindSelect
                chain={chain}
                typeSource="key"
                value={script}
                onValueChange={setScript}
            />

            <OptionalLabelField value={label} onValueChange={setLabel} />
        </FormDialog>
    )
}

const PATH_NOTE =
    "Its balance and history leave this wallet, but your seed phrase still holds the key. New address hands out the lowest unused index first, and Address at a custom path recreates any path."

const STANDALONE_NOTE =
    "Its balance and history leave this wallet, but the standalone key stays with its other addresses."

const SUBADDRESS_NOTE =
    "Its balance and history leave the list, but your Monero account still holds the key. New subaddress hands out the lowest unused index first, so it brings this one back."

interface Removal {
    location: DetailRow
    note: string
}

function removalOf(source: KeySource): Removal {
    switch (source.kind) {
        case "derived": {
            return {
                location: { label: "Path", value: source.path, copy: source.path },
                note: PATH_NOTE,
            }
        }
        case "subaddress": {
            return {
                location: {
                    label: "Subaddress",
                    value: `${String(source.major)}/${String(source.minor)}`,
                },
                note: SUBADDRESS_NOTE,
            }
        }
        case "imported": {
            return { location: { label: "Key", value: "Standalone key" }, note: STANDALONE_NOTE }
        }
    }
}

interface RemoveAddressDialogProps extends DialogStateProps {
    row: AddressRecord
}

export function RemoveAddressDialog({ row, ...dialog }: RemoveAddressDialogProps) {
    const balances = useQuery(moneyQueries.balances())
    const hasFunds = holdsFunds(balances.data ?? [], [row.id])
    const hasPendingSend = useQuery(txQueries.pendingSends([row.id])).data === true
    const removal = removalOf(row.source)

    const remove = useIpcMutation<null, number>({
        mutationFn: ipc.deleteAddress,
        errorTitle: "Could not remove the address",
        invalidates: ADDRESS_CHANGE_KEYS,
        successToast: "Address removed",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    return (
        <Dialog {...dialog} isLocked={remove.isPending}>
            <DialogPopup size="sm" hasCloseButton={!remove.isPending}>
                <DialogHeader>
                    <DialogTitle>Remove address</DialogTitle>
                    <DialogDescription render={<div />}>
                        <MonoWithCopy value={row.address} />
                    </DialogDescription>
                </DialogHeader>

                <DialogBody>
                    <DetailList items={[removal.location]} />
                    <p className="text-caption text-fg-muted">{removal.note}</p>
                    {hasFunds ? (
                        <Callout tone="warn" heading="This address still holds funds">
                            Jelly stops tracking them until you add the address back.
                        </Callout>
                    ) : null}
                    {hasPendingSend ? (
                        <Callout tone="warn" heading="A payment from this address is still pending">
                            It can still go through, but Jelly stops following it.
                        </Callout>
                    ) : null}
                </DialogBody>

                <DialogFooter>
                    <DialogClose
                        render={<Button variant="secondary" disabled={remove.isPending} />}
                    >
                        Cancel
                    </DialogClose>
                    <Button
                        variant="danger"
                        isLoading={remove.isPending}
                        onClick={() => {
                            remove.mutate(row.id)
                        }}
                    >
                        Remove
                    </Button>
                </DialogFooter>
            </DialogPopup>
        </Dialog>
    )
}

export const DELETE_PHRASE = "DELETE"

const PENDING_KEY_DELETION = (
    <Callout tone="danger" heading="A payment from this key is still pending">
        If it fails, the funds return to an address that only this key can spend from. Deleting the
        key cannot be undone.
    </Callout>
)

interface DeleteKey {
    addressId: number
    password: string
    confirmation: string
}

interface DeleteKeyDialogProps extends DialogStateProps {
    rows: readonly AddressRecord[]
    addressId: number
}

export function DeleteKeyDialog({ rows, addressId, ...dialog }: DeleteKeyDialogProps) {
    const balances = useQuery(moneyQueries.balances())
    const deleteKey = useIpcMutation<null, DeleteKey>({
        mutationFn: (variables) =>
            ipc.deleteKey(variables.addressId, variables.password, variables.confirmation),
        invalidates: ADDRESS_CHANGE_KEYS,
        shouldRefreshOnError: true,
        errorTitle: null,
        successToast: "Key deleted",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    const row = rows.find((entry) => entry.id === addressId)
    const holders = row === undefined ? [] : keyHolders(rows, row)
    const others = holders.filter((entry) => entry.id !== addressId)
    const holderIds = holders.map((holder) => holder.id)
    const hasFunds = holdsFunds(balances.data ?? [], holderIds)
    const hasPendingSend = useQuery(txQueries.pendingSends(holderIds)).data === true

    return (
        <TypedConfirmDialog
            {...dialog}
            title="Delete key"
            description={
                <>
                    Delete the private key for <Mono value={row?.address ?? ""} />. The seed phrase
                    cannot restore it, so export it first unless you no longer need it.
                    {hasFunds ? " Funds are still held under this key." : null}
                    {others.length > 0 ? (
                        <>
                            {" Its other addresses go with it."}
                            <span className="mt-1 flex flex-col gap-1">
                                {others.map((entry) => (
                                    <MiddleTruncate
                                        key={entry.id}
                                        value={entry.address}
                                        className="font-mono select-text"
                                    />
                                ))}
                            </span>
                        </>
                    ) : null}
                </>
            }
            consequence={hasPendingSend ? PENDING_KEY_DELETION : undefined}
            confirmationText={DELETE_PHRASE}
            confirmLabel="Delete key"
            isPasswordRequired
            isBusy={deleteKey.isPending}
            errorTitle="Could not delete the key"
            errorMessage={deleteKey.error === null ? null : describeFailure(deleteKey.error)}
            onConfirm={(confirmation, password) => {
                deleteKey.mutate({ addressId, password, confirmation })
            }}
        />
    )
}
