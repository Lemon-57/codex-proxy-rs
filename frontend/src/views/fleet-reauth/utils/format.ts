import type {
  FleetReauthAccount,
  FleetReauthAccountOutcome,
  FleetReauthFailureCategory,
  FleetReauthJob,
  FleetReauthLoginFailureDetail,
} from '@/api'
import { locale, t } from '@/i18n'

export type FleetReauthTagType = 'default' | 'primary' | 'success' | 'info' | 'warning' | 'danger'

export interface FleetReauthAuthorizationView {
  label: string
  tone: string
  history: string
  detail: string
  time: number | null
  timeLabel: string
}

export interface FleetReauthAuthorizationRowView extends FleetReauthAuthorizationView {
  source: string
}

export interface FleetReauthFailureView {
  label: string
  message: string
  failedAt: number
}

export function planKey(value: string | null) {
  return value?.trim().toLowerCase() || 'unknown'
}

export function planLabel(value: string | null) {
  switch (planKey(value)) {
    case 'team':
      return t('fleetReauth.plan.team')
    case 'business':
      return t('fleetReauth.plan.business')
    case 'plus':
      return t('fleetReauth.plan.plus')
    case 'pro':
      return t('fleetReauth.plan.pro')
    case 'prolite':
      return t('fleetReauth.plan.prolite')
    case 'promax':
      return t('fleetReauth.plan.promax')
    case 'go':
      return t('fleetReauth.plan.go')
    case 'enterprise':
      return t('fleetReauth.plan.enterprise')
    case 'education':
      return t('fleetReauth.plan.education')
    case 'free':
      return t('fleetReauth.plan.free')
    case 'unknown':
      return t('fleetReauth.plan.unknown')
    default:
      return value?.trim() || t('fleetReauth.plan.unknown')
  }
}

export function planTagType(value: string | null): FleetReauthTagType {
  const plan = value?.trim().toLowerCase()
  if (plan === 'team' || plan === 'business')
    return 'success'
  if (plan === 'plus')
    return 'info'
  if (plan?.startsWith('pro'))
    return 'primary'
  return 'default'
}

export function displayTime(value?: number | string | null) {
  if (value == null)
    return '—'
  const date = new Date(value)
  if (!Number.isFinite(date.getTime()))
    return '—'
  return date.toLocaleString(locale.value, { hour12: false })
}

// 后端完整时间为 YYYY-MM-DD HH:mm:ss 时只取日期，其他展示文本原样返回
export function dateOnly(display?: string | null) {
  if (!display || !/^\d{4}-\d{2}-\d{2}\s/.test(display))
    return display || ''
  return display.slice(0, 10)
}

export function statusText(account: FleetReauthAccount) {
  if (account.status === 'syncing')
    return t('fleetReauth.accountStatus.syncing')
  if (!account.enabled) {
    return account.status === 'error'
      ? t('fleetReauth.accountStatus.errorDisabled')
      : t('fleetReauth.accountStatus.disabled')
  }
  switch (account.status) {
    case 'normal':
      return t('fleetReauth.accountStatus.normal')
    case 'error':
      return t('fleetReauth.accountStatus.error')
    case 'quota_exhausted':
      return t('fleetReauth.accountStatus.quotaExhausted')
    case 'rate_limited':
      return t('fleetReauth.accountStatus.rateLimited')
    default:
      return account.status
  }
}

export function statusTone(account: FleetReauthAccount): FleetReauthTagType {
  if (!account.enabled) {
    return account.status === 'error'
      ? 'danger'
      : 'default'
  }
  if (account.status === 'normal')
    return 'success'
  if (account.status === 'error')
    return 'danger'
  if (account.status === 'quota_exhausted' || account.status === 'rate_limited')
    return 'warning'
  return 'default'
}

export function isActive(job?: FleetReauthJob) {
  return !!job && ['queued', 'running'].includes(job.status)
}

export function isUnfinished(job?: FleetReauthJob) {
  return !!job && ['failed', 'review', 'interrupted'].includes(job.status)
}

export function needsReauth(account: FleetReauthAccount) {
  return account.status === 'error'
}

export function resultMessage(job?: Pick<FleetReauthJob, 'message'>) {
  const message = job?.message || ''
  if (message.includes('工作区授权身份校验失败，未更改账号或提交凭据')) {
    return message.replaceAll(
      '工作区授权身份校验失败，未更改账号或提交凭据',
      t('fleetReauth.accountResult.historicalWorkspaceCheck'),
    )
  }
  if (message === '2FA 验证未通过，请检查原账号备注')
    return t('fleetReauth.accountResult.historicalTwoFactor')
  if (message === '协议登录未完成，请检查账号或代理后重试')
    return t('fleetReauth.accountResult.historicalLoginIncomplete')
  return message
}

export function progress(job?: Pick<FleetReauthJob, 'step'>) {
  switch (job?.step) {
    case 'queued':
      return t('fleetReauth.progress.queued')
    case 'preparing':
      return t('fleetReauth.progress.preparing')
    case 'session':
      return t('fleetReauth.progress.session')
    case 'session_restart':
      return t('fleetReauth.progress.sessionRestart')
    case 'login':
      return t('fleetReauth.progress.login')
    case 'mfa':
      return t('fleetReauth.progress.mfa')
    case 'mailshop_rt':
      return t('fleetReauth.progress.mailshopRt')
    case 'saving':
      return t('fleetReauth.progress.saving')
    case 'other_sessions':
      return t('fleetReauth.progress.otherSessions')
    case 'verify_refresh':
      return t('fleetReauth.progress.verifyRefresh')
    case 'success':
      return t('fleetReauth.progress.success')
    case 'free':
      return t('fleetReauth.progress.free')
    case 'failed':
    case 'login_rejected':
      return t('fleetReauth.progress.failed')
    case 'workspace':
      return t('fleetReauth.progress.workspace')
    case 'review':
      return t('fleetReauth.progress.review')
    case 'mailshop_no_rt':
      return t('fleetReauth.progress.mailshopNoRt')
    case 'import_start_failed':
      return t('fleetReauth.progress.importStartFailed')
    case 'interrupted':
      return t('fleetReauth.progress.interrupted')
    case 'cancelled':
      return t('fleetReauth.progress.cancelled')
    default:
      return t('fleetReauth.progress.signingIn')
  }
}

export function failureCategoryFromMessage(message?: string | null): FleetReauthFailureCategory {
  const text = message || ''
  if (text.includes('账号已被封禁或停用，上游拒绝继续登录'))
    return 'account_banned'
  if ([
    '上游要求邮箱验证码',
    '上游未能发送邮箱验证码',
    '上游拒绝邮箱验证码',
    '邮箱验证流程未完成',
  ].some(reason => text.includes(reason))) {
    return 'email_verification'
  }
  return 'other'
}

export function failureCategoryLabel(category?: FleetReauthFailureCategory | string) {
  if (category === 'email_verification')
    return t('fleetReauth.failureCategory.emailVerification')
  if (category === 'account_banned')
    return t('fleetReauth.failureCategory.accountBanned')
  return t('fleetReauth.failureCategory.loginFailed')
}

export function authorizationResult(
  account: Pick<FleetReauthAccount, 'status' | 'enabled' | 'automaticStatus'>,
  job?: FleetReauthJob,
  failure?: Pick<FleetReauthLoginFailureDetail, 'message' | 'failedAt'> & { label: string },
  outcome?: FleetReauthAccountOutcome,
): FleetReauthAuthorizationView {
  const jobTime = job
    ? job.finishedAt ?? job.startedAt ?? null
    : null
  const outcomeTime = outcome ? outcome.at : null
  const useOutcome = !isActive(job)
    && !!outcome
    && (jobTime == null || (outcomeTime != null && outcomeTime >= jobTime && job?.requestId !== outcome.requestId))
  const effectiveStatus = useOutcome ? outcome.status : job?.status
  const effectiveStep = useOutcome ? outcome.step : job?.step
  const effectiveMessage = useOutcome
    ? (outcome.message || '')
    : (job?.message || '')
  const effectiveTime = useOutcome ? outcomeTime : jobTime
  const effectiveTimeLabel = useOutcome
    ? t('fleetReauth.accountResult.previousEnded')
    : job
      ? (job.finishedAt != null
          ? t('fleetReauth.accountResult.currentEnded')
          : t('fleetReauth.accountResult.startedAt'))
      : ''
  const effectiveCategory = useOutcome
    ? outcome.category
    : (job?.status === 'failed'
        ? failureCategoryFromMessage(job.message)
        : undefined)

  if (account.status === 'normal' && !isActive(job) && effectiveStatus && effectiveStatus !== 'success') {
    return {
      label: t('fleetReauth.accountResult.noReauth'),
      tone: '',
      history: '',
      detail: '',
      time: null,
      timeLabel: '',
    }
  }

  const failureIsLatest = !!failure
    && account.status !== 'normal'
    && !isActive(job)
    && effectiveStatus !== 'success'
    && (effectiveTime == null || failure.failedAt > effectiveTime)
  if (failureIsLatest) {
    return {
      label: failure.label,
      tone: 'danger',
      history: '',
      detail: resultMessage({ message: failure.message }),
      time: failure.failedAt,
      timeLabel: t('fleetReauth.accountResult.previousEnded'),
    }
  }

  if (account.status === 'error' && effectiveStatus === 'success') {
    const previous = effectiveStep === 'free'
      ? t('fleetReauth.accountResult.historyLoginSuccess')
      : t('fleetReauth.accountResult.historyWritten')
    return {
      label: account.enabled
        ? t('fleetReauth.accountResult.currentError')
        : t('fleetReauth.accountResult.currentErrorDisabled'),
      tone: 'danger',
      history: t('fleetReauth.accountResult.lastPrefix', { value: previous }),
      detail: '',
      time: effectiveTime,
      timeLabel: t('fleetReauth.accountResult.previousEnded'),
    }
  }

  if (effectiveStatus === 'success') {
    const base = effectiveStep === 'free'
      ? t('fleetReauth.accountResult.loginSuccess')
      : t('fleetReauth.accountResult.written')
    return {
      label: account.enabled
        ? base
        : t('fleetReauth.accountResult.disabledSuffix', { value: base }),
      tone: 'success',
      history: '',
      detail: account.enabled
        ? ''
        : t('fleetReauth.accountResult.disabledDetail'),
      time: effectiveTime,
      timeLabel: effectiveTimeLabel,
    }
  }

  if (effectiveStatus === 'failed') {
    return {
      label: failureCategoryLabel(effectiveCategory),
      tone: 'danger',
      history: '',
      detail: resultMessage({ message: effectiveMessage }),
      time: effectiveTime,
      timeLabel: effectiveTimeLabel,
    }
  }

  const label = useOutcome
    ? progress({ step: outcome.step })
    : job
      ? progress(job)
      : account.status === 'normal'
        ? t('fleetReauth.accountResult.noReauth')
        : account.automaticStatus?.label || t('fleetReauth.accountResult.neverRun')
  const tone = effectiveStatus === 'review' || effectiveStatus === 'interrupted'
    ? 'danger'
    : ''
  return {
    label,
    tone,
    history: '',
    detail: effectiveMessage
      ? resultMessage({ message: effectiveMessage })
      : '',
    time: effectiveTime,
    timeLabel: effectiveTimeLabel,
  }
}
