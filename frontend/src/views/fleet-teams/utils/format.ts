export function formatFleetTeamDateTime(
  value: string | null | undefined,
  locale: string,
  includeSeconds = false,
) {
  if (!value)
    return ''

  const date = new Date(value)
  if (Number.isNaN(date.getTime()))
    return value

  const tag = locale === 'zh-Hans'
    ? 'zh-CN'
    : locale === 'zh-Hant'
      ? 'zh-TW'
      : 'en-US'
  return new Intl.DateTimeFormat(tag, {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    ...(includeSeconds
      ? { second: '2-digit' as const }
      : {}),
  }).format(date)
}

export function fleetTeamPercent(value: number | null | undefined) {
  if (value === null || value === undefined || !Number.isFinite(value))
    return null
  return Math.min(100, Math.max(0, value))
}
