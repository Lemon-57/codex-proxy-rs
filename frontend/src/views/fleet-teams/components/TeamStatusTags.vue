<script setup lang="ts">
import type { FleetTeamMother, FleetTeamTeam } from '@/api'

import { ZTag } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { fleetTeamStatusKind } from '../utils/teams'

const props = defineProps<{
  team: FleetTeamTeam
  mother?: FleetTeamMother | null
}>()

const { t } = useI18n({ useScope: 'global' })

const status = computed(() => {
  switch (fleetTeamStatusKind(props.team, props.mother)) {
    case 'online':
      return {
        label: t('fleetTeams.status.online'),
        type: 'success' as const,
      }
    case 'login_required':
      return {
        label: t('fleetTeams.status.loginRequired'),
        type: 'warning' as const,
      }
    case 'banned':
      return {
        label: t('fleetTeams.status.banned'),
        type: 'danger' as const,
      }
    case 'offline':
      return {
        label: t('fleetTeams.status.offline'),
        type: 'warning' as const,
      }
    default:
      return {
        label: t('fleetTeams.status.unconfigured'),
        type: 'default' as const,
      }
  }
})

const management = computed(() => {
  switch (props.mother?.managementStatus) {
    case 'forbidden':
      return {
        label: t('fleetTeams.status.managementForbidden'),
        type: 'danger' as const,
      }
    case 'auth_required':
      return {
        label: t('fleetTeams.status.credentialsInvalid'),
        type: 'warning' as const,
      }
    case 'degraded':
      return {
        label: t('fleetTeams.status.subscriptionBlocked'),
        type: 'warning' as const,
      }
    case 'blocked':
      return {
        label: t('fleetTeams.status.managementBlocked'),
        type: 'warning' as const,
      }
    default:
      return null
  }
})

const setup = computed(() => {
  if (fleetTeamStatusKind(props.team, props.mother) !== 'unconfigured' || props.mother?.lastTeamSetup?.ok)
    return null
  return props.mother?.lastTeamSetup?.attemptedAt
    ? {
        label: t('fleetTeams.status.discoveryFailed'),
        type: 'warning' as const,
      }
    : {
        label: t('fleetTeams.status.discoveryPending'),
        type: 'default' as const,
      }
})

const gateway = computed(() => {
  const summary = props.mother?.gateway
  if (summary?.stale || summary?.role === 'unknown' || summary?.checkError) {
    return {
      label: t('fleetTeams.gateway.statusUnchecked'),
      type: 'warning' as const,
      title: summary?.checkError || undefined,
    }
  }
  return summary?.role === 'mother'
    ? {
        label: t('fleetTeams.status.motherInGateway'),
        type: 'success' as const,
        title: undefined,
      }
    : {
        label: t('fleetTeams.status.motherNotInGateway'),
        type: 'warning' as const,
        title: undefined,
      }
})
</script>

<template>
  <div class="flex flex-wrap items-center gap-1.5">
    <ZTag v-if="mother?.lastMembersProbe?.ok === false" type="warning">
      {{ t('fleetTeams.detail.stale') }}
    </ZTag>
    <ZTag v-else-if="mother?.lastSubscriptionProbe?.ok === false" type="warning">
      {{ t('fleetTeams.detail.seatError') }}
    </ZTag>
    <ZTag v-else :type="status.type" :title="mother?.banReason || undefined">
      {{ status.label }}
    </ZTag>
    <ZTag v-if="management" :type="management.type">
      {{ management.label }}
    </ZTag>
    <ZTag v-if="setup" :type="setup.type" :title="mother?.lastTeamSetup?.message || undefined">
      {{ setup.label }}
    </ZTag>
    <ZTag :type="gateway.type" :title="gateway.title">
      {{ gateway.label }}
    </ZTag>
  </div>
</template>
