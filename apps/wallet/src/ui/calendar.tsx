import { CalendarDate, getLocalTimeZone, today } from "@internationalized/date"
import {
    Calendar as AriaCalendar,
    CalendarCell,
    CalendarGrid,
    CalendarGridBody,
    CalendarGridHeader,
    CalendarHeaderCell,
} from "react-aria-components/Calendar"
import type { CalendarRenderProps } from "react-aria-components/Calendar"
import { I18nProvider } from "react-aria-components/I18nProvider"

import { Button } from "@/ui/button.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { StepTransition } from "@/ui/step-transition.tsx"

const USER_REGION = new Intl.Locale(navigator.language).maximize().region ?? "US"

const LOCALE = `en-${USER_REGION}-u-ca-gregory`

const MONTH_FORMAT = new Intl.DateTimeFormat("en-US", { month: "long" })

const MONTHS_PER_YEAR = 12

const MONTH_NAMES = Array.from({ length: MONTHS_PER_YEAR }, (_, i) =>
    MONTH_FORMAT.format(new Date(2000, i)),
)

const YEAR_COUNT = 20

const WEEK_COUNT = 6

const CAPTION_POPUP_CLASSES = "max-h-[min(--spacing(56),var(--available-height))] min-w-28"

interface CalendarCaptionProps {
    state: CalendarRenderProps["state"]
    lastDay: CalendarDate
}

function CalendarCaption({ state, lastDay }: CalendarCaptionProps) {
    const { year, month } = state.visibleRange.start
    const monthNames = MONTH_NAMES.slice(0, year === lastDay.year ? lastDay.month : MONTHS_PER_YEAR)
    const years = Array.from({ length: YEAR_COUNT }, (_, i) => String(lastDay.year - i))

    return (
        <div className="flex items-center gap-1">
            <Select
                value={String(month)}
                onValueChange={(next) => {
                    state.setFocusedDate(state.focusedDate.set({ month: Number(next) }))
                }}
            >
                <SelectTrigger size="sm" className="min-w-0 flex-1 gap-1">
                    {MONTH_NAMES[month - 1]}
                </SelectTrigger>
                <SelectPopup align="start" className={CAPTION_POPUP_CLASSES}>
                    {monthNames.map((name, i) => (
                        <SelectItem key={name} value={String(i + 1)}>
                            {name}
                        </SelectItem>
                    ))}
                </SelectPopup>
            </Select>
            <Select
                value={String(year)}
                onValueChange={(next) => {
                    state.setFocusedDate(state.focusedDate.set({ year: Number(next) }))
                }}
            >
                <SelectTrigger size="sm" className="w-17 shrink-0 gap-1">
                    {year}
                </SelectTrigger>
                <SelectPopup align="start" className={CAPTION_POPUP_CLASSES}>
                    {years.map((option) => (
                        <SelectItem key={option} value={option}>
                            {option}
                        </SelectItem>
                    ))}
                </SelectPopup>
            </Select>
            <div className="flex shrink-0">
                <Button
                    variant="ghost"
                    size="icon-sm"
                    disabled={state.isPreviousVisibleRangeInvalid()}
                    onClick={() => {
                        state.focusPreviousPage()
                    }}
                >
                    <Icon name="previous" />
                </Button>
                <Button
                    variant="ghost"
                    size="icon-sm"
                    disabled={state.isNextVisibleRangeInvalid()}
                    onClick={() => {
                        state.focusNextPage()
                    }}
                >
                    <Icon name="next" />
                </Button>
            </div>
        </div>
    )
}

interface CalendarProps {
    value: Date | null
    onValueChange: (value: Date) => void
}

export function Calendar({ value, onValueChange }: CalendarProps) {
    const lastDay = today(getLocalTimeZone())

    return (
        <I18nProvider locale={LOCALE}>
            <AriaCalendar
                autoFocus
                className="flex w-56 flex-col gap-2"
                value={
                    value === null
                        ? null
                        : new CalendarDate(
                              value.getFullYear(),
                              value.getMonth() + 1,
                              value.getDate(),
                          )
                }
                minValue={new CalendarDate(lastDay.year - YEAR_COUNT + 1, 1, 1)}
                maxValue={lastDay}
                weeksInMonth={WEEK_COUNT}
                onChange={(date) => {
                    onValueChange(date.toDate(getLocalTimeZone()))
                }}
            >
                {({ state }) => (
                    <>
                        <CalendarCaption state={state} lastDay={lastDay} />
                        <StepTransition
                            step={
                                state.visibleRange.start.year * MONTHS_PER_YEAR +
                                state.visibleRange.start.month
                            }
                        >
                            <CalendarGrid weekdayStyle="short">
                                <CalendarGridHeader>
                                    {(day) => (
                                        <CalendarHeaderCell className="h-6 text-caption font-medium text-fg-faint">
                                            {day}
                                        </CalendarHeaderCell>
                                    )}
                                </CalendarGridHeader>
                                <CalendarGridBody>
                                    {(date) => (
                                        <CalendarCell
                                            date={date}
                                            className="flex size-8 items-center justify-center rounded-md text-body -outline-offset-2 transition-colors select-none hover:bg-hover data-disabled:pointer-events-none data-disabled:opacity-40 data-selected:bg-fg data-selected:text-canvas data-selected:hover:bg-fg/80 data-today:not-data-selected:not-hover:bg-surface"
                                        />
                                    )}
                                </CalendarGridBody>
                            </CalendarGrid>
                        </StepTransition>
                    </>
                )}
            </AriaCalendar>
        </I18nProvider>
    )
}
