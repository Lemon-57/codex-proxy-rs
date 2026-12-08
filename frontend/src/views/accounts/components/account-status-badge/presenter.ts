import type { Component } from 'vue'
import type { AccountErrorReason, AccountProtectionRule, AccountQuota, AccountStatus } from '@/api'
import { AlertTriangle, CircleCheck, Gauge, Power, Timer } from '@lucide/vue'
import { computed } from 'vue'
import { quotaWindowLabel } from '@/components/account-usage-window/presenter'
import { t } from '@/i18n'

import { errorReasonLabels, statusLabels, statusTones } from '../../constants'

type AccountStatusDisplayMode = AccountStatus | 'refresh_backoff'

type AccountStatusTone = (typeof statusTones)[AccountStatus]

interface AccountStatusDisplayDefinition {
  tone: AccountStatusTone
  label: string
  title?: string
  description: string
  recoveryHint: string
  icon: Component
}

interface AccountStatusStyle {
  text: string
  dot: string
  badge: string
  icon: string
}

interface AccountStatusPresentation {
  mode: AccountStatusDisplayMode
  statusStyle: AccountStatusStyle
  label: string
  title: string
  description: string
  recoveryHint: string
  icon: Component
  hasDetail: boolean
  errorText: string | null
  errorLink: { label: string, href: string } | null
  times: { key: string, label: string, value: string }[]
  protectionRules: AccountProtectionRule[]
  modelRateLimits: { model: string, remaining: string, untilDisplay: string }[]
  triggerLabel: string
}

interface AccountStatusPresentationInput {
  provider?: string
  quota?: AccountQuota
  status: AccountStatus
  errorReason: AccountErrorReason | null
  errorMessage: string | null
  rateLimitRecoveryDisplay: string | null
  rateLimitReason: 'upstream_rate_limit' | 'error_protection' | null
  protectionRules: AccountProtectionRule[]
  recoveryProbeRequired: boolean
  nextRefreshAt: string | null
  nextRefreshAtDisplay: string | null
  now: number
}

const statusStyles: Record<AccountStatusTone, AccountStatusStyle> = {
  success: {
    text: 'text-z-success-text',
    dot: 'bg-z-success',
    badge: 'bg-z-success-container text-z-success-on-container',
    icon: 'bg-z-success-container text-z-success-on-container',
  },
  danger: {
    text: 'text-z-error-text',
    dot: 'bg-z-error',
    badge: 'bg-z-error-container text-z-error-on-container',
    icon: 'bg-z-error-container text-z-error-on-container',
  },
  warning: {
    text: 'text-z-warning-text',
    dot: 'bg-z-warning',
    badge: 'bg-z-warning-container text-z-warning-on-container',
    icon: 'bg-z-warning-container text-z-warning-on-container',
  },
  info: {
    text: 'text-z-info-text',
    dot: 'bg-z-info',
    badge: 'bg-z-info-container text-z-info-on-container',
    icon: 'bg-z-info-container text-z-info-on-container',
  },
  normal: {
    text: 'text-z-text-secondary',
    dot: 'bg-z-text-quaternary',
    badge: 'bg-z-fill-quaternary text-z-text-secondary',
    icon: 'bg-z-fill-quaternary text-z-text-secondary',
  },
}

const displayDefinitions = computed<Record<AccountStatusDisplayMode, AccountStatusDisplayDefinition>>(() => ({
  quota_paused: {
    tone: statusTones.quota_paused,
    label: statusLabels.value.quota_paused,
    description: t('accounts.quotaSettings.reached', {
      windows: t('accounts.quota.general'),
    }),
    recoveryHint: t('accounts.quotaSettings.recovery'),
    icon: Gauge,
  },
  refresh_backoff: {
    tone: 'warning',
    label: t('accounts.status.retreating'),
    title: t('accounts.status.oauthRefreshBackoff'),
    description: t('accounts.status.refreshFailedHelp'),
    recoveryHint: t('accounts.status.retryScheduledHelp'),
    icon: Timer,
  },
  normal: {
    tone: statusTones.normal,
    label: statusLabels.value.normal,
    description: t('accounts.status.attentionHelp'),
    recoveryHint: t('accounts.status.retestHelp'),
    icon: CircleCheck,
  },
  quota_exhausted: {
    tone: statusTones.quota_exhausted,
    label: statusLabels.value.quota_exhausted,
    description: t('accounts.status.attentionHelp'),
    recoveryHint: t('accounts.status.retestHelp'),
    icon: Gauge,
  },
  rate_limited: {
    tone: statusTones.rate_limited,
    label: statusLabels.value.rate_limited,
    description: t('accounts.status.rateLimitedHelp'),
    recoveryHint: t('accounts.status.cooldownHelp'),
    icon: Timer,
  },
  disabled: {
    tone: statusTones.disabled,
    label: statusLabels.value.disabled,
    description: t('accounts.status.attentionHelp'),
    recoveryHint: t('accounts.status.retestHelp'),
    icon: Power,
  },
  error: {
    tone: statusTones.error,
    label: statusLabels.value.error,
    description: t('accounts.status.credentialsHelp'),
    recoveryHint: t('accounts.status.retestHelp'),
    icon: AlertTriangle,
  },
}))

const errorRecoveryHints = computed<Record<AccountErrorReason, string>>(() => ({
  account_unverified: t('accounts.status.reauthorizeHelp'),
  access_token_expired: t('accounts.status.reauthorizeHelp'),
  credential_expired: t('accounts.status.reauthorizeHelp'),
  credential_invalid: t('accounts.status.replaceCredentialsHelp'),
  account_banned: t('accounts.status.upstreamRestrictionHelp'),
  upstream_not_found: t('accounts.fields.upstreamNotFoundHelp'),
}))

function healthErrorLink(input: AccountStatusPresentationInput) {
  if (input.provider !== 'antigravity' || !input.errorMessage)
    return null
  const action = input.errorReason === 'account_unverified'
    ? {
        marker: ' Verify: ',
        label: t('accounts.fields.googleVerifyLink'),
      }
    : input.errorReason === 'account_banned'
      ? {
          marker: ' Appeal: ',
          label: t('accounts.fields.googleAppealLink'),
        }
      : null
  if (!action)
    return null
  const split = input.errorMessage.lastIndexOf(action.marker)
  if (split < 0)
    return null
  try {
    const url = new URL(input.errorMessage.slice(split + action.marker.length))
    if (url.protocol !== 'https:' || url.port || url.username || url.password
      || !(url.hostname === 'forms.gle' || url.hostname.endsWith('.google.com'))) {
      return null
    }
    return {
      text: input.errorMessage.slice(0, split),
      link: { label: action.label, href: url.href },
    }
  }
  catch {
    return null
  }
}

export function resolveAccountStatusPresentation(
  input: AccountStatusPresentationInput,
): AccountStatusPresentation {
  const isBackoff = input.status !== 'disabled'
    && input.nextRefreshAt !== null
    && Date.parse(input.nextRefreshAt) > input.now
  const mode: AccountStatusDisplayMode = isBackoff && input.status !== 'quota_paused'
    ? 'refresh_backoff'
    : input.status
  const quota = input.quota
  const modelRateLimits = (quota?.modelRateLimits ?? []).map((limit) => {
    const seconds = Math.max(0, Math.ceil((Date.parse(limit.until) - input.now) / 1000))
    return {
      model: limit.model,
      remaining: seconds > 0
        ? t('accounts.status.modelCooldownRemaining', { seconds })
        : t('accounts.status.modelCooldownEnded'),
      untilDisplay: limit.untilDisplay,
    }
  })
  const pausedWindows = mode === 'quota_paused' && quota
    ? quota.pausedWindows.map((key) => {
        const window = quota.windows.find(w => w.key === key)
        return {
          key,
          label: window
            ? quotaWindowLabel(window)
            : key,
          reset: window?.resetAtDisplay,
        }
      })
    : []
  const isProtected = mode === 'rate_limited' && input.rateLimitReason === 'error_protection'
  const waitsForProbe = isProtected && input.recoveryProbeRequired
  const definition = isProtected
    ? {
        ...displayDefinitions.value.rate_limited,
        label: t('accounts.status.errorProtection'),
        description: t('accounts.status.protectionFailuresHelp'),
        recoveryHint: waitsForProbe
          ? t('accounts.status.recoveryProbeHelp')
          : t('accounts.status.recoveryHelp'),
      }
    : mode === 'rate_limited' && modelRateLimits.length && !quota?.rateLimitedUntil
      ? {
          ...displayDefinitions.value.rate_limited,
          description: '',
        }
      : displayDefinitions.value[mode]
  const nextRefreshDisplay = isBackoff ? input.nextRefreshAtDisplay : null
  const reasonLabel = input.errorReason ? errorReasonLabels.value[input.errorReason] : null
  const title = definition.title ?? reasonLabel ?? definition.label
  const description = pausedWindows.length
    ? t('accounts.quotaSettings.reached', {
        windows: pausedWindows.map(w => w.label).join(' / '),
      })
    : definition.description
  const times: AccountStatusPresentation['times'] = []
  if (mode === 'rate_limited' && input.rateLimitRecoveryDisplay) {
    times.push({
      key: 'cooldown',
      label: waitsForProbe
        ? t('accounts.status.resumeDetection')
        : t('accounts.status.expectedToRecover'),
      value: input.rateLimitRecoveryDisplay,
    })
  }
  for (const window of pausedWindows) {
    if (window.reset && window.reset !== '—') {
      times.push({
        key: window.key,
        label: pausedWindows.length === 1
          ? t('accounts.quotaSettings.expectedReset')
          : t('accounts.quotaSettings.windowReset', { window: window.label }),
        value: window.reset,
      })
    }
  }
  if (nextRefreshDisplay) {
    times.push({
      key: 'refresh',
      label: t('accounts.status.tryNextTime'),
      value: nextRefreshDisplay,
    })
  }
  const agyOAuthHint = input.provider === 'antigravity'
    ? input.errorReason === 'account_unverified'
      ? t('accounts.fields.googleVerificationHelp')
      : input.errorReason === 'account_banned'
        ? t('accounts.fields.googleAppealHelp')
        : null
    : null
  const recoveryHint = mode !== 'refresh_backoff'
    && mode !== 'rate_limited'
    && input.errorReason
    ? agyOAuthHint ?? errorRecoveryHints.value[input.errorReason]
    : definition.recoveryHint
  const hasDetail = input.status === 'error' || mode === 'rate_limited' || isBackoff || mode === 'quota_paused' || modelRateLimits.length > 0
  const retry = nextRefreshDisplay
    ? t('accounts.status.nextAttempt', { nextRefreshDisplay })
    : ''
  const triggerLabel = t('accounts.status.clickOrFocusToViewDetails', {
    title,
    description: description || modelRateLimits.map(limit => limit.model).join(' / '),
    retry,
  })

  const errorDetail = healthErrorLink(input)

  return {
    mode,
    statusStyle: statusStyles[definition.tone],
    label: definition.label,
    title,
    description,
    recoveryHint,
    icon: definition.icon,
    hasDetail,
    errorText: errorDetail?.text ?? (input.errorMessage || null),
    errorLink: errorDetail?.link ?? null,
    times,
    modelRateLimits,
    protectionRules: isProtected
      ? input.protectionRules
      : [],
    triggerLabel,
  }
}
