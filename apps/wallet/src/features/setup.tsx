import { useQuery } from "@tanstack/react-query"
import { useNavigate } from "@tanstack/react-router"
import { useState } from "react"

import {
    EMPTY_MONERO_FORM,
    MONERO,
    MoneroFields,
    firstPaymentUnixSecs,
    moneroAccount,
    offsetPassphraseOf,
    validateMonero,
} from "@/features/setup-monero.tsx"
import type { MoneroErrors, MoneroForm } from "@/features/setup-monero.tsx"
import type {
    AccountPreview,
    ChainId,
    CreatedWallet,
    PassphraseInput,
    PassphrasePolicy,
    PhraseLength,
    WalletColor,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { MONERO_SEED_NOTE, chainName } from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { phraseWords } from "@/lib/format.ts"
import { weakPasswordHint } from "@/lib/password.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { patchWallet, useActiveWallet, walletKeys, walletQueries } from "@/query/wallet.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Checkbox } from "@/ui/checkbox.tsx"
import { ColorPicker } from "@/ui/color-picker.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { PasswordInput } from "@/ui/password-input.tsx"
import { SectionHeader } from "@/ui/section-header.tsx"
import { Segmented } from "@/ui/segmented.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { Textarea } from "@/ui/textarea.tsx"
import { notify } from "@/ui/toast.tsx"
import { ConnectionDialog } from "@/widgets/connection.tsx"
import { ClearClipboardButton, CopyButton } from "@/widgets/copyable.tsx"
import { DEFAULT_WALLET_COLOR, WalletAvatar } from "@/widgets/logos.tsx"
import { WordGrid, setSecretScreen, useSecretScreen } from "@/widgets/secret-reveal.tsx"

const ELECTRUM_PHRASE_LENGTH = 13

const POLYSEED_LENGTH = 16

const MONERO_SEED_LENGTH = 25

const PHRASE_LENGTHS: ReadonlySet<number> = new Set([
    12,
    ELECTRUM_PHRASE_LENGTH,
    15,
    POLYSEED_LENGTH,
    18,
    21,
    24,
    MONERO_SEED_LENGTH,
])

type SetupFlow = "create" | "restore"

interface FlowCopy {
    label: string
    hint: string
    submitLabel: string
    failureTitle: string
}

const FLOWS: readonly SetupFlow[] = ["create", "restore"]

const FLOW_COPY: Record<SetupFlow, FlowCopy> = {
    create: {
        label: "Create",
        hint: "Generate a new seed phrase.",
        submitLabel: "Create wallet",
        failureTitle: "Could not create the wallet",
    },
    restore: {
        label: "Restore",
        hint: "Use an existing seed phrase.",
        submitLabel: "Restore wallet",
        failureTitle: "Could not restore the wallet",
    },
}

interface WalletFormState {
    name: string
    color: WalletColor
    password: string
    confirm: string
    passphrasePolicy: PassphrasePolicy
    passphrase: string
    confirmPassphrase: string
    words: PhraseLength
    phrase: string
}

type WalletFormErrors = Partial<
    Record<"name" | "password" | "confirm" | "passphrase" | "confirmPassphrase" | "phrase", string>
>

const EMPTY_WALLET_FORM: WalletFormState = {
    name: "",
    color: DEFAULT_WALLET_COLOR,
    password: "",
    confirm: "",
    passphrasePolicy: "none",
    passphrase: "",
    confirmPassphrase: "",
    words: "twelve",
    phrase: "",
}

const NO_ERRORS: WalletFormErrors = {}

const NO_MONERO_ERRORS: MoneroErrors = {}

function toPassphraseInput(form: WalletFormState): PassphraseInput {
    return form.passphrasePolicy === "none"
        ? { kind: "none" }
        : { kind: form.passphrasePolicy, value: form.passphrase }
}

function validateWalletForm(form: WalletFormState, flow: SetupFlow): WalletFormErrors {
    const errors: WalletFormErrors = {}

    if (form.name.trim() === "") {
        errors.name = "Name the wallet."
    }
    if (form.password === "") {
        errors.password = "Enter a password."
    }
    if (form.confirm !== form.password) {
        errors.confirm = "The passwords do not match."
    }

    if (form.passphrasePolicy !== "none" && form.passphrase === "") {
        errors.passphrase = "Enter a passphrase or choose no passphrase."
    }
    if (form.passphrasePolicy !== "none" && form.confirmPassphrase !== form.passphrase) {
        errors.confirmPassphrase = "The passphrases do not match."
    }

    if (flow === "restore") {
        const count = phraseWords(form.phrase).length
        if (count === 0) {
            errors.phrase = "Paste your seed phrase."
        } else if (!PHRASE_LENGTHS.has(count)) {
            errors.phrase = "Enter 12, 15, 18, 21 or 24 words."
        }
    }

    return errors
}

const PHRASE_LENGTH_ITEMS: readonly { value: PhraseLength; label: string }[] = [
    { value: "twelve", label: "12 words" },
    { value: "twenty_four", label: "24 words" },
]

const PASSPHRASE_POLICIES: readonly PassphrasePolicy[] = ["none", "stored", "prompt"]

const PASSPHRASE_POLICY_LABELS: Record<PassphrasePolicy, string> = {
    none: "No passphrase",
    stored: "Save in wallet",
    prompt: "Ask when unlocking",
}

const PASSPHRASE_HINTS: Record<PassphrasePolicy, string> = {
    none: "The seed phrase alone restores the wallet. A passphrase is an optional addition to it, not your password.",
    stored: "Save the passphrase in this wallet. Back it up separately for recovery. Without it, the seed phrase opens a different wallet.",
    prompt: "Enter it each time you unlock. Back it up or you will lose access to your funds. Without it, the seed phrase opens a different wallet.",
}

interface PhraseFieldProps {
    phrase: string
    error: string | undefined
    onPhraseChange: (phrase: string) => void
}

function PhraseField({ phrase, error, onPhraseChange }: PhraseFieldProps) {
    useSecretScreen()

    return (
        <Field
            label="Seed phrase"
            error={error}
            hint="Separate the words with spaces. Close any screen sharing first."
        >
            <Textarea
                rows={3}
                autoComplete="off"
                spellCheck={false}
                placeholder="Enter your seed phrase."
                value={phrase}
                onChange={(e) => {
                    onPhraseChange(e.target.value)
                }}
            />
        </Field>
    )
}

interface WalletFieldsProps {
    flow: SetupFlow
    form: WalletFormState
    errors: WalletFormErrors
    onChange: (patch: Partial<WalletFormState>) => void
}

function WalletFields({ flow, form, errors, onChange }: WalletFieldsProps) {
    const passwordWarning = weakPasswordHint(form.password)

    return (
        <>
            <div className="flex items-start gap-3">
                <Field label="Wallet name" error={errors.name} className="min-w-0 flex-1">
                    <Input
                        autoComplete="off"
                        value={form.name}
                        onChange={(e) => {
                            onChange({ name: e.target.value })
                        }}
                    />
                </Field>
                <Field label="Color">
                    <ColorPicker
                        value={form.color}
                        attachment={<WalletAvatar color={form.color} />}
                        onValueChange={(color) => {
                            onChange({ color })
                        }}
                    />
                </Field>
            </div>

            {flow === "create" ? (
                <Field label="Phrase length">
                    <Segmented
                        value={form.words}
                        items={PHRASE_LENGTH_ITEMS}
                        onValueChange={(words) => {
                            onChange({ words })
                        }}
                    />
                </Field>
            ) : null}

            {flow === "restore" ? (
                <PhraseField
                    phrase={form.phrase}
                    error={errors.phrase}
                    onPhraseChange={(phrase) => {
                        onChange({ phrase })
                    }}
                />
            ) : null}

            <div className="grid grid-cols-2 items-start gap-3">
                <Field
                    label="Password"
                    error={errors.password}
                    hint={
                        passwordWarning === null ? (
                            "Use this password to unlock the wallet on this device."
                        ) : (
                            <span className="text-warn">{passwordWarning}</span>
                        )
                    }
                >
                    <PasswordInput
                        autoComplete="new-password"
                        value={form.password}
                        onChange={(e) => {
                            onChange({ password: e.target.value })
                        }}
                    />
                </Field>
                <Field label="Confirm password" error={errors.confirm}>
                    <PasswordInput
                        autoComplete="new-password"
                        value={form.confirm}
                        onChange={(e) => {
                            onChange({ confirm: e.target.value })
                        }}
                    />
                </Field>
            </div>

            <Field label="Passphrase" hint={PASSPHRASE_HINTS[form.passphrasePolicy]}>
                <Select
                    value={form.passphrasePolicy}
                    onValueChange={(policy) => {
                        onChange({
                            passphrasePolicy: policy,
                            ...(policy === "none" ? { passphrase: "", confirmPassphrase: "" } : {}),
                        })
                    }}
                >
                    <SelectTrigger className="w-full">
                        {PASSPHRASE_POLICY_LABELS[form.passphrasePolicy]}
                    </SelectTrigger>
                    <SelectPopup>
                        {PASSPHRASE_POLICIES.map((policy) => (
                            <SelectItem key={policy} value={policy}>
                                {PASSPHRASE_POLICY_LABELS[policy]}
                            </SelectItem>
                        ))}
                    </SelectPopup>
                </Select>
            </Field>

            {form.passphrasePolicy === "none" ? null : (
                <div className="grid grid-cols-2 items-start gap-3">
                    <Field
                        label="Enter passphrase"
                        error={errors.passphrase}
                        hint={
                            form.passphrase === form.passphrase.trim()
                                ? undefined
                                : "The space at the start or end is part of this passphrase."
                        }
                    >
                        <PasswordInput
                            autoComplete="off"
                            value={form.passphrase}
                            onChange={(e) => {
                                onChange({ passphrase: e.target.value })
                            }}
                        />
                    </Field>
                    <Field label="Confirm passphrase" error={errors.confirmPassphrase}>
                        <PasswordInput
                            autoComplete="off"
                            value={form.confirmPassphrase}
                            onChange={(e) => {
                                onChange({ confirmPassphrase: e.target.value })
                            }}
                        />
                    </Field>
                </div>
            )}
        </>
    )
}

interface PhraseBackupProps {
    phrase: string
    walletName: string
    hasOwnMoneroSeed: boolean
    onDone: () => void
}

const MONERO_BACKUP_NOTE =
    "Most other wallets need the 25-word Monero seed from there to open your Monero."

function PhraseBackup({ phrase, walletName, hasOwnMoneroSeed, onDone }: PhraseBackupProps) {
    const [isAcknowledged, setIsAcknowledged] = useState(false)
    const [isVisible, setIsVisible] = useState(false)
    const [isOnClipboard, setIsOnClipboard] = useState(false)
    const words = phraseWords(phrase)

    useSecretScreen()

    return (
        <div className="flex h-full flex-col gap-3 p-3">
            <SectionHeader
                title={`Back up ${walletName}`}
                description={`Write these ${String(words.length)} words on paper in this order.`}
                actions={
                    <>
                        {isOnClipboard ? (
                            <ClearClipboardButton
                                size="sm"
                                onCleared={() => {
                                    setIsOnClipboard(false)
                                }}
                            />
                        ) : null}
                        <Button
                            variant="ghost"
                            size="sm"
                            onClick={() => {
                                setIsVisible(!isVisible)
                            }}
                        >
                            <Icon name={isVisible ? "hide" : "reveal"} />
                            {isVisible ? "Hide" : "Show"}
                        </Button>
                        <CopyButton
                            value={phrase}
                            size="icon-sm"
                            isSensitive
                            onCopied={() => {
                                setIsOnClipboard(true)
                            }}
                        />
                    </>
                }
            />

            <Callout tone="danger" heading="Keep your seed phrase private">
                {`These words can restore your wallet. Back up your passphrase too, if you use one. You can view the phrase again in Security settings with your password. ${hasOwnMoneroSeed ? MONERO_SEED_NOTE : MONERO_BACKUP_NOTE} Close any screen sharing before you show the words.`}
            </Callout>

            <div className="-mx-3 min-h-0 flex-1 scroll-y-3">
                <WordGrid words={words} isBlurred={!isVisible} />
            </div>

            <div className="flex shrink-0 items-center justify-between">
                <label className="flex items-center gap-2 text-body">
                    <Checkbox checked={isAcknowledged} onCheckedChange={setIsAcknowledged} />
                    I backed up the seed phrase
                </label>
                <Button disabled={!isAcknowledged} onClick={onDone}>
                    Continue
                </Button>
            </div>
        </div>
    )
}

interface SecondReadingProps {
    chain: ChainId
    onDone: () => void
}

function SecondReading({ chain, onDone }: SecondReadingProps) {
    const name = chainName(chain)
    return (
        <div className="flex h-full items-center justify-center px-6">
            <div className="w-full max-w-md space-y-3">
                <Callout tone="warn" heading={`This phrase also opens a ${name} wallet`}>
                    {`Jelly restored the wallet. The same words are a valid phrase of ${name}'s own wallets too, which gives another address. If they come from such a wallet, open ${name}, choose Import key under Addresses, and enter them there.`}
                </Callout>
                <div className="flex justify-end">
                    <Button onClick={onDone}>Continue</Button>
                </div>
            </div>
        </div>
    )
}

async function saveRestoreDate(firstUsedUnixSecs: number): Promise<void> {
    try {
        await ipc.setRestoreDate(MONERO, firstUsedUnixSecs)
    } catch (error) {
        notify.failure(
            "Could not use the Monero date",
            `${describeFailure(error)} The wallet is saved. Set the date under Chains in Settings.`,
        )
    }
}

interface SetupFormProps {
    onCreated: (created: CreatedWallet, hasOwnMoneroSeed: boolean) => void
    onSecondReading: (chain: ChainId) => void
}

function SetupForm({ onCreated, onSecondReading }: SetupFormProps) {
    const navigate = useNavigate()
    const wallets = useQuery(walletQueries.all())
    const { isUnlocked } = useActiveWallet()

    const [flow, setFlow] = useState<SetupFlow>("create")
    const [form, setForm] = useState<WalletFormState>(EMPTY_WALLET_FORM)
    const [moneroForm, setMoneroForm] = useState<MoneroForm>(EMPTY_MONERO_FORM)
    const [hasAttempted, setHasAttempted] = useState(false)
    const [isConnectionOpen, setIsConnectionOpen] = useState(false)

    const preview = useIpcMutation<AccountPreview>({
        mutationFn: () =>
            ipc.previewAccount(MONERO, moneroForm.words, offsetPassphraseOf(moneroForm)),
        errorTitle: null,
    })

    const submit = useIpcMutation<ChainId | null, SetupFlow>({
        mutationFn: async (submittedFlow) => {
            const { color, password, words } = form
            const account = moneroAccount(moneroForm, preview.data)
            const firstPayment = firstPaymentUnixSecs(
                moneroForm,
                preview.data,
                submittedFlow === "restore",
            )
            const name = form.name.trim()
            const passphrase = toPassphraseInput(form)
            if (submittedFlow === "restore") {
                const phrase = phraseWords(form.phrase).join(" ")
                const secondReading = await ipc.importSeedWallet(
                    name,
                    color,
                    password,
                    phrase,
                    passphrase,
                    account,
                )
                if (firstPayment !== null) {
                    await saveRestoreDate(firstPayment)
                }
                return secondReading
            }
            const created = await ipc.createSeedWallet(
                name,
                color,
                password,
                words,
                passphrase,
                account,
            )
            await setSecretScreen(true)
            onCreated(created, account !== null)
            if (firstPayment !== null) {
                await saveRestoreDate(firstPayment)
            }
            return null
        },
        errorTitle: null,
        onDone: (secondReading, submittedFlow) => {
            if (secondReading !== null) {
                onSecondReading(secondReading)
            } else if (submittedFlow === "restore") {
                void navigate({ to: "/wallet", replace: true })
            }
        },
    })

    const hasWallets = (wallets.data?.length ?? 0) > 0
    const validationErrors = validateWalletForm(form, flow)
    const errors = hasAttempted ? validationErrors : NO_ERRORS
    const isRestoring = flow === "restore"
    const moneroValidationErrors = validateMonero(moneroForm, preview.data, isRestoring)
    const moneroErrors = hasAttempted ? moneroValidationErrors : NO_MONERO_ERRORS
    const isValid =
        Object.keys(validationErrors).length === 0 &&
        Object.keys(moneroValidationErrors).length === 0
    const isBusy = submit.isPending || submit.isSuccess

    function handleSubmit(): void {
        setHasAttempted(true)
        if (!isBusy && isValid) {
            submit.mutate(flow)
        }
    }

    return (
        <div className="flex h-full">
            <aside className="flex w-48 shrink-0 flex-col gap-2 p-2">
                <Segmented
                    value={flow}
                    variant="cards"
                    orientation="vertical"
                    isDisabled={isBusy}
                    onValueChange={(next) => {
                        setFlow(next)
                        setHasAttempted(false)
                        submit.reset()
                    }}
                    items={FLOWS.map((value) => ({
                        value,
                        label: (
                            <>
                                <span className="text-body font-medium">
                                    {FLOW_COPY[value].label}
                                </span>
                                <span className="text-caption text-fg-faint">
                                    {FLOW_COPY[value].hint}
                                </span>
                            </>
                        ),
                    }))}
                />

                <Button
                    variant="ghost"
                    size="sm"
                    className="mt-auto justify-start"
                    onClick={() => {
                        setIsConnectionOpen(true)
                    }}
                >
                    <Icon name="settings" />
                    Network settings
                </Button>

                {hasWallets ? (
                    <Button
                        variant="ghost"
                        size="sm"
                        className="justify-start"
                        disabled={isBusy}
                        onClick={() => {
                            void navigate({ to: "/unlock" })
                        }}
                    >
                        <Icon name="back" />
                        {isUnlocked ? "Back to the wallet" : "Back to unlock"}
                    </Button>
                ) : (
                    <p className="px-1 pb-1 text-caption text-fg-faint">
                        Jelly stores your keys on this device.
                    </p>
                )}

                <ConnectionDialog open={isConnectionOpen} onOpenChange={setIsConnectionOpen} />
            </aside>

            <main className="min-w-0 flex-1">
                <form
                    className="flex h-full flex-col"
                    onSubmit={(e) => {
                        e.preventDefault()
                        handleSubmit()
                    }}
                >
                    <div className="min-h-0 flex-1 scroll-y-4">
                        <div className="mx-auto max-w-page space-y-3 py-3">
                            <WalletFields
                                flow={flow}
                                form={form}
                                errors={errors}
                                onChange={(patch) => {
                                    setForm((current) => ({ ...current, ...patch }))
                                }}
                            />
                            <MoneroFields
                                form={moneroForm}
                                errors={moneroErrors}
                                preview={preview}
                                isRestoring={isRestoring}
                                onChange={(patch) => {
                                    setMoneroForm((current) => ({ ...current, ...patch }))
                                }}
                            />

                            {submit.error === null ? null : (
                                <Callout tone="danger" heading={FLOW_COPY[flow].failureTitle}>
                                    {describeFailure(submit.error)}
                                </Callout>
                            )}
                        </div>
                    </div>

                    <div className="flex shrink-0 justify-end p-3">
                        <Button type="submit" isLoading={isBusy}>
                            {FLOW_COPY[flow].submitLabel}
                        </Button>
                    </div>
                </form>
            </main>
        </div>
    )
}

export function SetupView() {
    const navigate = useNavigate()
    const [created, setCreated] = useState<CreatedWallet | null>(null)
    const [hasOwnMoneroSeed, setHasOwnMoneroSeed] = useState(false)
    const [secondReading, setSecondReading] = useState<ChainId | null>(null)

    const finishBackup = useIpcMutation<null, number>({
        mutationFn: ipc.finishBackup,
        errorTitle: "Could not save that you backed up the wallet",
        invalidates: [walletKeys.root],
        optimistic: (client, walletId) => {
            patchWallet(client, walletId, (wallet) => ({ ...wallet, isBackedUp: true }))
        },
    })

    function openWallet(): void {
        void navigate({ to: "/wallet", replace: true })
    }

    if (secondReading !== null) {
        return <SecondReading chain={secondReading} onDone={openWallet} />
    }

    if (created === null) {
        return (
            <SetupForm
                onCreated={(next, hasOwnSeed) => {
                    setCreated(next)
                    setHasOwnMoneroSeed(hasOwnSeed)
                }}
                onSecondReading={setSecondReading}
            />
        )
    }

    return (
        <PhraseBackup
            phrase={created.phrase}
            walletName={created.wallet.name}
            hasOwnMoneroSeed={hasOwnMoneroSeed}
            onDone={() => {
                finishBackup.mutate(created.wallet.id)
                setCreated(null)
                openWallet()
            }}
        />
    )
}
