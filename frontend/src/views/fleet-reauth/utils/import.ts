import type { FleetReauthAccount, FleetReauthJob } from '@/api'
import { t } from '@/i18n'
import { credentialFieldCandidates } from './credentialFields'
import {
  displayTime,
  isActive,
  isUnfinished,
  planLabel,
  progress,
  resultMessage,
  statusText,
} from './format'

export type FleetReauthImportIssueCode = 'tooLarge' | 'empty' | 'tooMany' | 'format' | 'twoFactorOrRt' | 'duplicate'

export interface FleetReauthImportIssue {
  code: FleetReauthImportIssueCode
  line?: number
}

export type FleetReauthImportPreview
  = | {
    ok: true
    total: number
    valid: number
    rtCount: number
    normalized: string
  }
  | {
    ok: false
    total: number
    valid: number
    rtCount: number
    issue: FleetReauthImportIssue
  }

export interface FleetReauthImportResultView {
  saved: boolean
  label: string
  tone: '' | 'success' | 'danger'
  current: string
  original: string
  followup: string
  note: string
  issue: string
  action: string
}

export interface FleetReauthImportEntry {
  job: FleetReauthJob
  view: FleetReauthImportResultView
}

type FleetReauthImportReadState = 'loading' | 'partial' | 'unavailable' | 'ready'

const MAX_IMPORT_BYTES = 2 * 1024 * 1024
const MAX_NOTES_BYTES = 2000
const MAX_REFRESH_TOKEN_BYTES = 32768
const MAX_EMAIL_BYTES = 254
const REQUEST_ID_PLACEHOLDER = '00000000-0000-4000-8000-000000000000'
const encoder = new TextEncoder()

function utf8Length(value: string) {
  return encoder.encode(value).length
}

function validTwoFactor(value: string) {
  const secret = value.trim().replaceAll(' ', '').toUpperCase()
  const core = secret.replace(/=+$/, '')
  return core.length >= 16
    && [0, 2, 4, 5, 7].includes(core.length % 8)
    && /^[A-Z2-7]+$/.test(core)
    && (!secret.includes('=') || secret.length % 8 === 0)
}

function hasControlCharacter(value: string) {
  for (const character of value) {
    const code = character.codePointAt(0) ?? 0
    if (code <= 0x1F || (code >= 0x7F && code <= 0x9F))
      return true
  }
  return false
}

function isValidEmail(value: string) {
  if (utf8Length(value) > MAX_EMAIL_BYTES || /\s/.test(value))
    return false
  const parts = value.split('@')
  return parts.length === 2 && !!parts[0] && !!parts[1]?.includes('.')
}

interface ParsedImportLine {
  ok: true
  email: string
  hasRefreshToken: boolean
}

interface InvalidImportLine {
  ok: false
  code: 'format' | 'twoFactorOrRt'
}

function fieldLayout(fields: string[]):
  | { ok: true, noteFields: number, twoFactor: string, refreshToken?: string }
  | { ok: false, code: 'format' | 'twoFactorOrRt' } {
  if (![3, 4, 5, 6].includes(fields.length)
    || fields.some(value => !value || hasControlCharacter(value))
    || !isValidEmail(fields[0] ?? '')) {
    return { ok: false, code: 'format' }
  }

  let noteFields: number
  if (fields.length === 3) {
    noteFields = 3
  }
  else if (fields.length === 6) {
    if (!validTwoFactor(fields[4] ?? ''))
      return { ok: false, code: 'twoFactorOrRt' }
    noteFields = 5
  }
  else if (fields.length === 5) {
    if (validTwoFactor(fields[4] ?? ''))
      noteFields = 5
    else if (validTwoFactor(fields[3] ?? ''))
      noteFields = 4
    else
      return { ok: false, code: 'twoFactorOrRt' }
  }
  else {
    if (validTwoFactor(fields[3] ?? ''))
      noteFields = 4
    else if (validTwoFactor(fields[2] ?? ''))
      noteFields = 3
    else
      return { ok: false, code: 'twoFactorOrRt' }
  }
  return {
    ok: true,
    noteFields,
    twoFactor: fields[noteFields - 1] ?? '',
    refreshToken: fields[noteFields],
  }
}

function notesMatch(
  notes: string,
  twoFactor: string,
  email: string,
) {
  if (!validTwoFactor(twoFactor)
    || utf8Length(notes) > MAX_NOTES_BYTES
    || /[\r\n\0]/.test(notes)) {
    return false
  }
  return credentialFieldCandidates(notes).some((parts) => {
    const noteEmail = parts[0]?.trim() ?? ''
    return parts.length >= 3
      && parts.length <= 5
      && noteEmail.toLowerCase() === email.trim().toLowerCase()
      && parts.slice(1).every(part => !!part)
  })
}

function refreshTokenValid(refreshToken: string | undefined) {
  return refreshToken === undefined
    || (utf8Length(refreshToken) <= MAX_REFRESH_TOKEN_BYTES && !/\s/.test(refreshToken))
}

function parseImportLine(line: string): ParsedImportLine | InvalidImportLine {
  let sawStructurallyValid = false
  for (const fields of credentialFieldCandidates(line)) {
    const layout = fieldLayout(fields)
    if (!layout.ok) {
      if (layout.code === 'twoFactorOrRt')
        sawStructurallyValid = true
      continue
    }
    sawStructurallyValid = true
    const notes = fields.slice(0, layout.noteFields).join('----')
    if (notesMatch(notes, layout.twoFactor, fields[0] ?? '')
      && refreshTokenValid(layout.refreshToken)) {
      return {
        ok: true,
        email: (fields[0] ?? '').toLowerCase(),
        hasRefreshToken: layout.refreshToken !== undefined,
      }
    }
  }
  return {
    ok: false,
    code: sawStructurallyValid ? 'twoFactorOrRt' : 'format',
  }
}

export function previewImportText(text: string): FleetReauthImportPreview {
  const lines = text
    .split(/\r?\n/)
    .map((line, index) => ({
      line: line.trim(),
      number: index + 1,
    }))
    .filter(item => item.line)
  const base = { total: lines.length, valid: 0, rtCount: 0 }
  const normalized = text.replace(/\r\n/g, '\n')
  const requestBytes = utf8Length(JSON.stringify({
    line: normalized,
    requestId: REQUEST_ID_PLACEHOLDER,
    groupIds: [],
  }))

  if (utf8Length(normalized) > MAX_IMPORT_BYTES || requestBytes > MAX_IMPORT_BYTES) {
    return {
      ...base,
      ok: false,
      issue: { code: 'tooLarge' },
    }
  }
  if (!lines.length) {
    return {
      ...base,
      ok: false,
      issue: { code: 'empty' },
    }
  }
  if (lines.length > 1000) {
    return {
      ...base,
      ok: false,
      issue: { code: 'tooMany' },
    }
  }

  const seen = new Set<string>()
  let valid = 0
  let rtCount = 0
  for (const { line, number } of lines) {
    const parsed = parseImportLine(line)
    if (!parsed.ok) {
      return {
        ...base,
        valid,
        rtCount,
        ok: false,
        issue: { code: parsed.code, line: number },
      }
    }
    if (seen.has(parsed.email)) {
      return {
        ...base,
        valid,
        rtCount,
        ok: false,
        issue: { code: 'duplicate', line: number },
      }
    }
    seen.add(parsed.email)
    valid += 1
    if (parsed.hasRefreshToken)
      rtCount += 1
  }

  return {
    ok: true,
    total: lines.length,
    valid,
    rtCount,
    normalized,
  }
}

export function importValidationMessage(issue: FleetReauthImportIssue) {
  switch (issue.code) {
    case 'tooLarge':
      return t('fleetReauth.importValidation.tooLarge')
    case 'empty':
      return t('fleetReauth.importValidation.empty')
    case 'tooMany':
      return t('fleetReauth.importValidation.tooMany')
    case 'format':
      return t('fleetReauth.importValidation.format', { line: issue.line ?? 0 })
    case 'twoFactorOrRt':
      return t('fleetReauth.importValidation.twoFactorOrRt', { line: issue.line ?? 0 })
    case 'duplicate':
      return t('fleetReauth.importValidation.duplicate', { line: issue.line ?? 0 })
  }
}

function importLabel(job: FleetReauthJob, update: boolean, waiting: boolean, saved: boolean) {
  if (isUnfinished(job)) {
    if (job.status === 'review') {
      return update
        ? t('fleetReauth.imports.labelRtReviewFailed')
        : t('fleetReauth.imports.labelImportReviewFailed')
    }
    return update
      ? t('fleetReauth.imports.labelRtFailed')
      : t('fleetReauth.imports.labelImportFailed')
  }
  if (job.status === 'success') {
    return update
      ? t('fleetReauth.imports.labelRtSuccess')
      : t('fleetReauth.imports.labelImportSuccess')
  }
  if (job.status === 'cancelled') {
    return update
      ? t('fleetReauth.imports.labelRtCancelled')
      : t('fleetReauth.imports.labelImportCancelled')
  }
  if (update) {
    return waiting
      ? t('fleetReauth.imports.labelRtQueued')
      : t('fleetReauth.imports.labelRtUpdating')
  }
  if (saved) {
    return waiting
      ? t('fleetReauth.imports.labelStoredQueued')
      : t('fleetReauth.imports.labelStoredAuthorizing')
  }
  return waiting
    ? t('fleetReauth.imports.labelQueued')
    : t('fleetReauth.imports.labelImporting')
}

export function importResult(
  job: FleetReauthJob,
  accounts: FleetReauthAccount[],
  latest?: FleetReauthJob,
  readState: FleetReauthImportReadState = 'ready',
): FleetReauthImportResultView {
  const jobEmail = job.importInfo?.email.toLowerCase()
  const account = accounts.find(account =>
    !!job.accountId
    && account.id === job.accountId
    && !!account.email
    && !!jobEmail
    && account.email.toLowerCase() === jobEmail)
  const matches = jobEmail
    ? accounts.filter(account => !!account.email && account.email.toLowerCase() === jobEmail)
    : []
  const existing = matches.length === 1
    ? matches[0]
    : undefined
  const update = job.importInfo?.rtUpdate === true
  const saved = !!account && (!update || job.status === 'success')
  const waiting = job.status === 'queued' && job.step === 'queued'
  const failed = isUnfinished(job)
  const label = importLabel(job, update, waiting, saved)
  const tone: FleetReauthImportResultView['tone'] = failed
    ? 'danger'
    : job.status === 'success'
      ? 'success'
      : ''

  const accountSummary = account
    ? t('fleetReauth.imports.currentAccount', {
        plan: planLabel(account.planType || 'unknown'),
        status: statusText(account),
        groups: account.groups.map(group => group.name).join(' / ') || t('fleetReauth.table.ungrouped'),
      })
    : ''
  const current = account
    ? `${saved && failed
      ? t('fleetReauth.imports.storedPrefix')
      : ''}${accountSummary}`
    : update
      ? (existing
          ? t('fleetReauth.imports.currentUpdateExisting', {
              plan: planLabel(existing.planType || 'unknown'),
              status: statusText(existing),
            })
          : t('fleetReauth.imports.currentUpdateUnknown'))
      : existing
        ? t('fleetReauth.imports.currentExisting', {
            plan: planLabel(existing.planType || 'unknown'),
            status: statusText(existing),
          })
        : waiting
          ? t('fleetReauth.imports.currentWaiting')
          : readState === 'loading'
            ? t('fleetReauth.imports.currentLoading')
            : readState === 'partial'
              ? t('fleetReauth.imports.currentPartial')
              : readState === 'unavailable'
                ? t('fleetReauth.imports.currentUnavailable')
                : isActive(job)
                  ? t('fleetReauth.imports.currentActive')
                  : t('fleetReauth.imports.currentMissing')

  const original = `${displayTime(job.finishedAt ?? job.startedAt ?? null)}${job.implementationVersion
    ? ` · ${job.implementationVersion}`
    : ''} · ${isActive(job)
    ? progress(job)
    : label} · ${resultMessage(job) || t('fleetReauth.imports.originalMissing')}`
  const followup = latest && latest.requestId !== job.requestId
    ? t('fleetReauth.imports.followupRecord', {
        time: displayTime(latest.finishedAt ?? latest.startedAt ?? null),
        progress: progress(latest),
        message: resultMessage(latest) || t('fleetReauth.imports.followupMissing'),
      })
    : ''
  const note = !isActive(job) && latest?.status === 'success' && latest.requestId !== job.requestId
    ? t('fleetReauth.imports.followupCompletedNote')
    : ''
  const issue = failed
    ? resultMessage(job) || t('fleetReauth.imports.issueMissing')
    : ''
  const action = job.status === 'review'
    ? t('fleetReauth.imports.reviewAction')
    : ''

  return {
    saved,
    label,
    tone,
    current,
    original,
    followup,
    note,
    issue,
    action,
  }
}

export function visibleImportJobs(jobs: FleetReauthJob[]) {
  const imports = jobs.filter(job => job.importInfo)
  const batch = (job: FleetReauthJob) => job.requestId.split(':', 1).at(0) ?? job.requestId
  const latest = imports.at(-1)
  if (!latest)
    return []
  const visible = new Set(imports.filter(isActive).map(batch))
  visible.add(batch(latest))
  return imports.filter(job => visible.has(batch(job)))
}
