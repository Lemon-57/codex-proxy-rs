<script setup lang="ts">
import type { FleetTeamMother, FleetTeamTeam } from '@/api'

import { ZPopover, ZTag } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { formatFleetTeamDateTime } from '../utils/format'
import { fleetTeamStatusKind, spaceLabels, spaceStatus, statusLabels } from '../utils/teams'

const props = defineProps<{
  team: FleetTeamTeam
  now?: number
  managementInvalid: boolean
  mother?: FleetTeamMother | null
}>()

const { t, locale } = useI18n({ useScope: 'global' })

const owner = computed(() => fleetTeamStatusKind(props.team, props.mother, props.now))
const kind = computed(() => spaceStatus(props.team, props.mother, props.managementInvalid, props.now))
const tone = computed(() => {
  switch (kind.value) {
    case 'allBanned':
    case 'unavailable':
      return 'danger'
    case 'normal':
      return 'success'
    case 'managed':
      return 'info'
    default:
      return 'warning'
  }
})
const management = computed(() => {
  if (props.managementInvalid || props.mother?.managementStatus === 'unavailable')
    return t('fleetTeams.status.managementInvalid')
  if (props.mother?.managementStatus === 'degraded')
    return t('fleetTeams.status.subscriptionBlocked')
  if (props.mother?.managementStatus === 'blocked')
    return t('fleetTeams.status.managementBlocked')
  if (props.mother?.managementStatus === 'ready' && props.mother.lastMembersProbe?.ok !== false && props.team.rosterVerified)
    return t('fleetTeams.status.managementReady')
  return t('fleetTeams.memberStatus.unverified')
})
const gateway = computed(() => {
  const summary = props.mother?.gateway
  if (!summary || summary.stale || summary.role === 'unknown')
    return t('fleetTeams.gateway.statusUnchecked')
  if (summary.workspaceMismatch)
    return t(statusLabels[owner.value])
  if (summary.groupMismatch)
    return t(statusLabels.mismatch)
  return summary.role === 'mother'
    ? t('fleetTeams.status.motherInGateway')
    : t('fleetTeams.status.motherNotInGateway')
})

function banSourceLabel(source?: string | null) {
  switch (source) {
    case 'reauth':
      return t('fleetTeams.status.banSources.reauth')
    case 'reauth_import':
      return t('fleetTeams.status.banSources.reauth_import')
    case 'team_quota_probe':
      return t('fleetTeams.status.banSources.team_quota_probe')
    case 'team_oauth_recovery':
      return t('fleetTeams.status.banSources.team_oauth_recovery')
    case 'team_credential_login':
      return t('fleetTeams.status.banSources.team_credential_login')
    case 'gateway_summary':
      return t('fleetTeams.status.banSources.gateway_summary')
    case 'manual_backfill':
      return t('fleetTeams.status.banSources.manual_backfill')
    default:
      return source || t('fleetTeams.status.banSources.unknown')
  }
}

const banDetails = computed(() => {
  const mother = props.mother
  const evidence = mother?.banEvidence
  if (!mother || owner.value !== 'banned')
    return null
  const evidenceText = [
    evidence?.code,
    evidence?.status
      ? `HTTP ${evidence.status}`
      : null,
  ].filter(Boolean).join(' · ')
  return {
    reason: mother.banReason || t(statusLabels.banned),
    first: mother.bannedAt || null,
    last: mother.banConfirmedAt || evidence?.detectedAt || null,
    source: evidence?.source
      ? banSourceLabel(evidence.source)
      : '',
    evidence: evidenceText,
  }
})
</script>

<template>
  <ZPopover :trigger="['hover', 'click']" placement="top">
    <template #reference>
      <button type="button" class="inline-flex cursor-help flex-wrap items-center gap-1.5 border-0 bg-transparent p-0 text-left">
        <ZTag :type="tone">
          {{ t(spaceLabels[kind]) }}
        </ZTag>
        <span v-if="team.memberSummary?.banned" class="text-z-xs tabular-nums text-z-text-secondary">
          {{ t(mother?.lastMembersProbe?.ok === false || !team.rosterVerified ? 'fleetTeams.status.snapshotBans' : 'fleetTeams.status.banCount', { banned: team.memberSummary.banned, total: team.memberSummary.total }) }}
        </span>
      </button>
    </template>
    <div class="max-w-72 space-y-1 wrap-break-word text-z-sm">
      <div class="font-medium">
        {{ t('fleetTeams.status.motherState', { status: t(statusLabels[owner]) }) }}
      </div>
      <div>{{ management }}</div>
      <div>{{ gateway }}</div>
      <div v-if="team.memberSummary?.groupMismatch">
        {{ t('fleetTeams.status.wrongGroups', { count: team.memberSummary.groupMismatch }) }}
      </div>
      <div v-if="mother?.lastMembersProbe?.ok === false">
        {{ t('fleetTeams.detail.stale') }}
      </div>
      <div v-if="mother?.lastSubscriptionProbe?.ok === false">
        {{ t('fleetTeams.detail.seatError') }}
      </div>
      <div v-if="kind === 'unconfigured'">
        {{ mother?.lastTeamSetup?.message || t('fleetTeams.status.discoveryPending') }}
      </div>
      <template v-if="banDetails">
        <div v-if="mother?.banReason">
          {{ banDetails.reason }}
        </div>
        <div v-if="banDetails?.first">
          {{ t('fleetTeams.status.banFirst', { time: formatFleetTeamDateTime(banDetails.first, locale) }) }}
        </div>
        <div v-if="banDetails?.last">
          {{ t('fleetTeams.status.banLast', { time: formatFleetTeamDateTime(banDetails.last, locale) }) }}
        </div>
        <div v-if="banDetails?.source">
          {{ t('fleetTeams.status.banSource', { source: banDetails.source }) }}
        </div>
        <div v-if="banDetails?.evidence">
          {{ t('fleetTeams.status.banEvidence', { evidence: banDetails.evidence }) }}
        </div>
        <div class="opacity-70">
          {{ t('fleetTeams.status.banAutoStopped') }}
        </div>
      </template>
    </div>
  </ZPopover>
</template>
