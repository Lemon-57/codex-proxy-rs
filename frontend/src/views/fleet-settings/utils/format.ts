import { numberLocale } from '@/utils/format'

export function formatSettingsTime(value?: string | null) {
  if (!value)
    return '—'
  const date = new Date(value)
  if (Number.isNaN(date.getTime()))
    return value
  return new Intl.DateTimeFormat(numberLocale(), {
    dateStyle: 'medium',
    timeStyle: 'medium',
  }).format(date)
}

export function emailsToText(value: unknown) {
  if (Array.isArray(value))
    return value.filter((entry): entry is string => typeof entry === 'string').join('\n')
  return typeof value === 'string'
    ? value
    : ''
}

export function textToEmails(value: string) {
  return [
    ...new Set(value
      .split(/\r?\n|[,，;；\s]+/)
      .map(entry => entry.trim())
      .filter(Boolean)),
  ]
}
