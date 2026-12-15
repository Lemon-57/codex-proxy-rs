import type { SelectOption } from '@codex-proxy/ui'
import type { ReauthSettingsForm } from './types'
import type { FleetSettingsGateway, FleetSettingsTeamSettings } from '@/api'
import { computed } from 'vue'
import { t } from '@/i18n'

export function defaultTeamSettings(): FleetSettingsTeamSettings {
  return {
    autoRefill: true,
    threshold: 10,
    checkInterval: 60,
    kickOnExhausted: true,
    kickWindow: '5h',
    kickAfterHours: 12,
    promoteJoinedAccounts: true,
    concurrency: 3,
  }
}

export function defaultGatewaySettings(): FleetSettingsGateway {
  return {
    poolGroupId: null,
    memberGroupId: null,
    motherGroupId: null,
    member: {
      concurrencyLimit: 5,
      weight: 1,
    },
    mother: {
      concurrencyLimit: 5,
      weight: 1,
    },
  }
}

export function defaultReauthForm(): ReauthSettingsForm {
  return {
    poolUrl: '',
    poolToken: '',
    mailshopRtApiKey: '',
    mailcomKey: '',
    mailshopRtEmailsText: '',
    concurrency: 6,
  }
}

export const kickWindowOptions = computed<SelectOption<string>[]>(() => [
  {
    label: t('fleetSettings.team.kickWindowFiveHours'),
    value: '5h',
  },
  {
    label: t('fleetSettings.team.kickWindowSevenDays'),
    value: '7d',
  },
  {
    label: t('fleetSettings.team.kickWindowTime'),
    value: 'time',
  },
])
