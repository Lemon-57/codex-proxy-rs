<script setup lang="ts">
import type { FleetTeamMemberView } from '../utils/teams'
import type {
  FleetTeamCancelInvitePayload,
  FleetTeamChild,
  FleetTeamGatewayAccount,
  FleetTeamGatewayRelease,
  FleetTeamMemberTarget,
  FleetTeamMother,
  FleetTeamTeam,
} from '@/api'

import {
  ZButton,
  ZCheckbox,
  ZConfirmDialog,
  ZDialog,
  ZIconButton,
  ZPopover,
  ZTable,
  ZTag,
} from '@codex-proxy/ui'
import {
  Check,
  MailX,
  RefreshCw,
  ShieldCheck,
  Trash2,
  UserMinus,
  UserRoundCheck,
} from '@lucide/vue'
import { computed, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { fleetTeamMemberColumns } from '../constants'
import { fleetTeamPercent, formatFleetTeamDateTime } from '../utils/format'
import {
  fleetTeamDailyRotation,
  fleetTeamDisplayName,
  fleetTeamMemberTarget,
  fleetTeamPrimaryOwnerEmail,
  fleetTeamSeatNumbers,
  fleetTeamWorkspaceId,
  resolveFleetTeamMembers,
  statusLabels,
} from '../utils/teams'
import TeamStatusTags from './TeamStatusTags.vue'

type ConfirmKind = 'normalize' | 'clear' | 'remove-one' | 'remove-many' | 'promote' | 'cancel-invite'

interface PendingConfirm {
  kind: ConfirmKind
  title: string
  description: string
  confirmText: string
  destructive?: boolean
  target?: FleetTeamMemberTarget
  targets?: FleetTeamMemberTarget[]
  ids?: string[]
  childId?: string
  cancelPayload?: FleetTeamCancelInvitePayload
}

const props = defineProps<{
  team: FleetTeamTeam
  refillReason?: string
  now?: number
  mother: FleetTeamMother | null
  managementInvalid: boolean
  children: FleetTeamChild[]
  loading?: boolean
  busy: boolean
}>()

const emit = defineEmits<{
  sync: []
  check: []
  promote: [ids: string[]]
  normalize: []
  removeOne: [target: FleetTeamMemberTarget]
  removeMany: [targets: FleetTeamMemberTarget[]]
  cancelInvite: [childId: string, payload: FleetTeamCancelInvitePayload]
  clear: []
}>()

const { t, locale } = useI18n({ useScope: 'global' })
const open = defineModel<boolean>({ required: true })
const selectedKeys = shallowRef<Set<string>>(new Set())
const pendingConfirm = shallowRef<PendingConfirm | null>(null)
const confirmOpen = shallowRef(false)

const memberRows = computed(() => resolveFleetTeamMembers(props.team, props.children, props.mother, props.now).map(row => ({
  ...row,
  availability: accountStatus(row),
})))
const snapshot = computed(() => props.mother?.lastMembersProbe?.ok === false || !props.team.rosterVerified)
const latestAttempt = computed(() => props.mother?.lastWorkspaceSyncAt || props.team.lastSync)
const syncErrors = computed(() => {
  const messages = [props.mother?.lastMembersProbe, props.mother?.lastSubscriptionProbe]
    .filter(probe => probe?.ok === false)
    .map(probe => probe?.message?.trim())
    .filter(Boolean)
  return [
    ...new Set(messages),
  ].join(' · ')
})
const memberCount = computed(() => memberRows.value.filter(row => !row.pendingInvite).length)
const teamName = computed(() => fleetTeamDisplayName(props.team, props.mother) || props.team.id)
const workspaceId = computed(() => fleetTeamWorkspaceId(props.team, props.mother))
const ownersLabel = computed(() => {
  const emails = (props.team.owners || []).map(owner => owner.email).filter(Boolean)
  if (emails.length)
    return emails.join(', ')
  return fleetTeamPrimaryOwnerEmail(props.team, props.mother) || '—'
})
const seats = computed(() => fleetTeamSeatNumbers(props.team))
const daily = computed(() => fleetTeamDailyRotation(props.mother, props.team))
const selectableKeys = computed(() => memberRows.value.filter(row => row.selectable).map(row => row.key))
const selectedRows = computed(() => memberRows.value.filter(row => selectedKeys.value.has(row.key)))
const selectedRowKeys = computed(() => [...selectedKeys.value])
const allSelected = computed(() => (
  selectableKeys.value.length > 0
  && selectableKeys.value.every(key => selectedKeys.value.has(key))
))
const indeterminate = computed(() => (
  !allSelected.value
  && selectableKeys.value.some(key => selectedKeys.value.has(key))
))
const selectedPromotableIds = computed(() => selectedRows.value
  .filter(row => row.canPromote && row.childId)
  .map(row => row.childId as string))
const selectedRemovalTargets = computed(() => selectedRows.value
  .filter(row => row.canRemove)
  .map(fleetTeamMemberTarget))
const selectedPendingInviteCount = computed(() => selectedRows.value.filter(row => row.canCancelInvite).length)

const rotationProgress = computed(() => props.team.rotationProgress || props.mother?.rotationProgress || null)
const progressLabel = computed(() => {
  switch (rotationProgress.value?.status) {
    case 'running':
      return t('fleetTeams.progress.running')
    case 'completed':
      return t('fleetTeams.progress.completed')
    case 'partial':
      return t('fleetTeams.progress.partial')
    case 'failed':
      return t('fleetTeams.progress.failed')
    default:
      return t('fleetTeams.progress.none')
  }
})
const progressType = computed(() => {
  switch (rotationProgress.value?.status) {
    case 'running':
      return 'info' as const
    case 'completed':
      return 'success' as const
    case 'partial':
      return 'warning' as const
    case 'failed':
      return 'danger' as const
    default:
      return 'default' as const
  }
})

function toggleRow(key: string) {
  const row = memberRows.value.find(item => item.key === key)
  if (!row?.selectable)
    return
  const next = new Set(selectedKeys.value)
  if (next.has(key))
    next.delete(key)
  else
    next.add(key)
  selectedKeys.value = next
}

function toggleAll() {
  if (allSelected.value) {
    selectedKeys.value = new Set()
    return
  }
  selectedKeys.value = new Set(selectableKeys.value)
}

function seatTypeLabel(type: string | null | undefined) {
  const value = String(type || '').toLowerCase()
  if (!value)
    return '—'
  if (value === 'prolite' || value === 'pro' || value === 'premium')
    return t('fleetTeams.seatTypes.prolite')
  if (value === 'usage_based')
    return t('fleetTeams.seatTypes.usageBased')
  if (value === 'default' || value === 'standard')
    return t('fleetTeams.seatTypes.default')
  return t('fleetTeams.seatTypes.other', { value: type })
}

// 与后端 reauth_link::MANUAL_CODES 一致：RS 侧明确不能自动重新授权的原因
const manualReauthCodes = new Set([
  'attempted',
  'review',
  'notes',
  'proxy',
  'identity',
  'paused',
  'ineligible',
  'ambiguous',
  'full',
])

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

function accountStatus(row: FleetTeamMemberView) {
  const gateway = row.gateway
  const reauth = row.rsReauth
  const warning = (label: string, reason?: string | null) => ({ label, reason, type: 'warning' as const })
  if (row.banned) {
    const evidence = row.banEvidence
    const evidenceText = [
      evidence?.code,
      evidence?.status
        ? `HTTP ${evidence.status}`
        : null,
    ].filter(Boolean).join(' · ')
    return {
      label: t('fleetTeams.memberStatus.banned'),
      type: 'danger' as const,
      reason: [
        row.banReason,
        row.bannedAt
          ? t('fleetTeams.status.banFirst', {
              time: formatFleetTeamDateTime(row.bannedAt, locale.value),
            })
          : null,
        row.banConfirmedAt
          ? t('fleetTeams.status.banLast', {
              time: formatFleetTeamDateTime(row.banConfirmedAt, locale.value),
            })
          : null,
        evidence?.source
          ? t('fleetTeams.status.banSource', {
              source: banSourceLabel(evidence.source),
            })
          : null,
        evidenceText
          ? t('fleetTeams.status.banEvidence', { evidence: evidenceText })
          : null,
      ].filter(Boolean).join(' · ') || null,
    }
  }
  const kind = row.accountKind
  if (kind === 'online') {
    return {
      label: t(statusLabels.online),
      type: 'success' as const,
      reason: null,
    }
  }
  if (kind && (kind !== 'unlinked' || row.isMother)) {
    const reason = kind === 'quota_review'
      ? t('fleetTeams.memberStatus.quotaReviewReason')
      : gateway?.checkError || gateway?.errorReason
    return warning(t(statusLabels[kind]), reason)
  }
  const authorization = row.localChild?.authorizationResult || row.account.authorizationResult
  if (authorization?.status === 'review_required' || authorization?.status === 'ban_review')
    return warning(t('fleetTeams.status.authorizationReview'))
  if (reauth?.status === 'submitted')
    return warning(t('fleetTeams.memberStatus.rsReauthPending'), reauth.message)
  if (row.authTerminal || (reauth?.status === 'skipped' && manualReauthCodes.has(reauth.code || '')))
    return warning(t('fleetTeams.memberStatus.manualRequired'), row.authTerminal?.message || reauth?.message)
  if (reauth && [
    'failed',
    'unknown',
    'review',
    'cancelled',
  ].includes(reauth.status || '')) {
    return warning(t('fleetTeams.memberStatus.rsReauthFailed'), reauth.message)
  }
  if (reauth?.recheck?.ok === false)
    return warning(t('fleetTeams.memberStatus.rsReauthRecheckFailed'), reauth.recheck.message)
  return warning(t('fleetTeams.memberStatus.unlinked'))
}

function gatewayGroupNames(gateway: FleetTeamGatewayAccount | null | undefined) {
  return [
    ...new Set((gateway?.groups || []).map(group => group.name?.trim()).filter(Boolean)),
  ]
}

function gatewayReleaseMessage(release: FleetTeamGatewayRelease) {
  return String(release.lastError?.message || '').trim()
    || String(release.lastError?.code || '').trim()
}

function gatewayReleaseLabel(release: FleetTeamGatewayRelease) {
  const count = Math.max(1, Math.trunc(Number(release.attempts) || 0))
  const message = gatewayReleaseMessage(release)
  return message
    ? t('fleetTeams.gateway.pendingRelease', { count, message })
    : t('fleetTeams.gateway.pendingReleaseNoMessage', { count })
}

function quotaText(value: number | null) {
  const percent = fleetTeamPercent(value)
  if (percent !== null && percent > 0 && percent < 1)
    return '<1%'
  return percent === null
    ? '—'
    : `${Math.round(percent)}%`
}

function quotaClass(value: number | null) {
  const percent = fleetTeamPercent(value)
  if (percent === null)
    return 'text-z-text-quaternary'
  if (percent <= 0)
    return 'text-z-error'
  if (percent <= 10)
    return 'text-z-warning'
  return 'text-z-success'
}

function quotaBarClass(value: number | null) {
  const percent = fleetTeamPercent(value)
  if (percent === null)
    return 'bg-z-fill-tertiary'
  if (percent <= 0)
    return 'bg-z-error'
  if (percent <= 10)
    return 'bg-z-warning'
  return 'bg-z-success'
}

function requestNormalize() {
  pendingConfirm.value = {
    kind: 'normalize',
    title: t('fleetTeams.detail.confirmNormalizeTitle'),
    description: t('fleetTeams.detail.confirmNormalizeDescription'),
    confirmText: t('fleetTeams.detail.normalizeOwners'),
  }
  confirmOpen.value = true
}

function requestClear() {
  pendingConfirm.value = {
    kind: 'clear',
    title: t('fleetTeams.detail.confirmClearTitle'),
    description: t('fleetTeams.detail.confirmClearDescription'),
    confirmText: t('fleetTeams.detail.clearMembers'),
    destructive: true,
  }
  confirmOpen.value = true
}

function requestRemoveOne(row: FleetTeamMemberView) {
  pendingConfirm.value = {
    kind: 'remove-one',
    title: t('fleetTeams.detail.confirmRemoveTitle'),
    description: t('fleetTeams.detail.confirmRemoveDescription', { email: row.email || '—' }),
    confirmText: t('fleetTeams.detail.removeMember'),
    destructive: true,
    target: fleetTeamMemberTarget(row),
  }
  confirmOpen.value = true
}

function requestRemoveSelected() {
  if (!selectedRemovalTargets.value.length)
    return
  pendingConfirm.value = {
    kind: 'remove-many',
    title: t('fleetTeams.detail.confirmRemoveManyTitle'),
    description: t('fleetTeams.detail.confirmRemoveManyDescription', {
      count: selectedRemovalTargets.value.length,
    }),
    confirmText: t('fleetTeams.detail.removeSelected', { count: selectedRemovalTargets.value.length }),
    destructive: true,
    targets: selectedRemovalTargets.value,
  }
  confirmOpen.value = true
}

function requestPromote(ids: string[], count: number) {
  if (!ids.length)
    return
  pendingConfirm.value = {
    kind: 'promote',
    title: t('fleetTeams.detail.confirmPromoteTitle'),
    description: t('fleetTeams.detail.confirmPromoteDescription', { count }),
    confirmText: t('fleetTeams.detail.promoteMembers', { count }),
    ids,
  }
  confirmOpen.value = true
}

function requestPromoteSelected() {
  requestPromote(selectedPromotableIds.value, selectedPromotableIds.value.length)
}

function requestPromoteOne(row: FleetTeamMemberView) {
  if (!row.childId)
    return
  requestPromote([row.childId], 1)
}

function requestCancelInvite(row: FleetTeamMemberView) {
  if (!row.childId)
    return
  const inviteWorkspaceId = workspaceId.value || String(row.localChild?.pendingWorkspaceId || '')
  const cancelPayload: FleetTeamCancelInvitePayload = {}
  if (props.mother?.id)
    cancelPayload.motherId = props.mother.id
  if (inviteWorkspaceId)
    cancelPayload.workspaceId = inviteWorkspaceId
  if (row.account.inviteId)
    cancelPayload.inviteId = row.account.inviteId
  if (row.localChild?.deviceId)
    cancelPayload.deviceId = row.localChild.deviceId
  pendingConfirm.value = {
    kind: 'cancel-invite',
    title: t('fleetTeams.detail.confirmCancelInviteTitle'),
    description: t('fleetTeams.detail.confirmCancelInviteDescription', { email: row.email || '—' }),
    confirmText: t('fleetTeams.detail.cancelInvite'),
    childId: row.childId,
    cancelPayload,
  }
  confirmOpen.value = true
}

function confirmAction() {
  const pending = pendingConfirm.value
  confirmOpen.value = false
  pendingConfirm.value = null
  if (!pending || props.busy)
    return
  switch (pending.kind) {
    case 'normalize':
      emit('normalize')
      break
    case 'clear':
      emit('clear')
      break
    case 'remove-one':
      if (pending.target)
        emit('removeOne', pending.target)
      break
    case 'remove-many':
      if (pending.targets?.length)
        emit('removeMany', pending.targets)
      break
    case 'promote':
      if (pending.ids?.length)
        emit('promote', pending.ids)
      break
    case 'cancel-invite':
      if (pending.childId)
        emit('cancelInvite', pending.childId, pending.cancelPayload || {})
      break
  }
}

watch(memberRows, (rows) => {
  const available = new Set(rows.map(row => row.key))
  const next = new Set([...selectedKeys.value].filter(key => available.has(key)))
  if (next.size !== selectedKeys.value.size)
    selectedKeys.value = next
})
watch(() => props.team.id, () => {
  selectedKeys.value = new Set()
  pendingConfirm.value = null
  confirmOpen.value = false
})
</script>

<template>
  <ZDialog
    v-model="open"
    :title="t('fleetTeams.detail.title', { name: teamName })"
    :description="t('fleetTeams.detail.description')"
    width="86rem"
  >
    <div class="grid gap-5">
      <section class="grid gap-3 rounded-z bg-z-fill-quaternary p-4 sm:grid-cols-2 lg:grid-cols-4">
        <div class="min-w-0">
          <span class="text-z-xs font-emphasis text-z-text-tertiary">{{ t('fleetTeams.fields.owner') }}</span>
          <strong class="mt-1 block wrap-break-word text-z-sm text-z-text">{{ ownersLabel }}</strong>
        </div>
        <div class="min-w-0">
          <span class="text-z-xs font-emphasis text-z-text-tertiary">{{ t('fleetTeams.fields.seats') }}</span>
          <strong class="mt-1 block text-z-sm tabular-nums text-z-text">
            {{ seats.used ?? '—' }} / {{ seats.entitled ?? '—' }}
          </strong>
          <span v-if="seats.reserved" class="mt-0.5 block text-z-xs text-z-warning">
            {{ t('fleetTeams.seats.reserved', { count: seats.reserved }) }}
          </span>
        </div>
        <div class="min-w-0">
          <span class="text-z-xs font-emphasis text-z-text-tertiary">{{ t('fleetTeams.fields.dailyRotation') }}</span>
          <strong class="mt-1 block text-z-sm tabular-nums text-z-text">
            {{ daily.count }} / {{ daily.limit }}
          </strong>
          <span class="mt-0.5 block text-z-xs text-z-text-tertiary">
            {{ t('fleetTeams.detail.dailyRemaining', { count: daily.remaining }) }}
          </span>
        </div>
        <div class="min-w-0">
          <span class="text-z-xs font-emphasis text-z-text-tertiary">{{ t(mother?.lastMembersProbe?.ok === false ? 'fleetTeams.detail.lastFailed' : 'fleetTeams.detail.lastAttempt') }}</span>
          <strong class="mt-1 block text-z-sm text-z-text">
            {{ formatFleetTeamDateTime(latestAttempt, locale) || t('fleetTeams.time.notSynced') }}
          </strong>
          <span class="mt-0.5 block text-z-xs text-z-text-tertiary">
            {{ loading ? '—' : t('fleetTeams.detail.memberCount', { count: memberCount }) }}
          </span>
        </div>
      </section>

      <div class="flex flex-wrap items-center gap-3">
        <TeamStatusTags :team="team" :now="now" :mother="mother" :management-invalid="managementInvalid" />
        <span v-if="snapshot || mother?.lastSubscriptionProbe?.ok === false" class="text-z-sm text-z-warning">
          {{ snapshot ? (team.lastSync ? t('fleetTeams.detail.snapshotHint') : t('fleetTeams.detail.syncSourceLocal')) : t('fleetTeams.detail.seatError') }}
        </span>
        <ZPopover v-if="syncErrors" trigger="hover-click" placement="top">
          <template #reference>
            <button type="button" class="cursor-help border-0 bg-transparent p-0 text-z-xs text-z-link">
              {{ t('fleetTeams.detail.syncReason') }}
            </button>
          </template>
          <div class="max-w-80 wrap-break-word text-z-sm">
            {{ syncErrors }}
          </div>
        </ZPopover>
      </div>
      <section
        v-if="rotationProgress"
        class="flex flex-wrap items-center justify-between gap-3 rounded-z border border-z-border px-4 py-3"
      >
        <div class="min-w-0">
          <span class="text-z-xs font-emphasis text-z-text-tertiary">{{ t('fleetTeams.fields.lastRefill') }}</span>
          <p class="mt-1 mb-0 wrap-break-word text-z-sm text-z-text-secondary">
            {{ refillReason || rotationProgress.message || t('fleetTeams.progress.noSummary') }}
          </p>
        </div>
        <ZTag :type="progressType">
          {{ progressLabel }}
        </ZTag>
      </section>

      <div class="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h3 class="m-0 text-z font-heavy text-z-text">
            {{ t('fleetTeams.detail.membersTitle') }}
          </h3>
          <p class="mt-1 mb-0 text-z-xs text-z-text-tertiary">
            {{ t('fleetTeams.detail.lastSync') }} {{ formatFleetTeamDateTime(team.lastSync, locale) || t('fleetTeams.time.notSynced') }}
            · {{ t('fleetTeams.detail.checked', { time: formatFleetTeamDateTime(team.lastCheck, locale) || '—' }) }}
          </p>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <ZButton variant="plain" :disabled="busy || !mother" @click="emit('sync')">
            <template #icon>
              <RefreshCw class="size-4" />
            </template>
            {{ t('fleetTeams.detail.syncMembers') }}
          </ZButton>
          <ZButton variant="plain" :disabled="busy || !mother" @click="emit('check')">
            <template #icon>
              <Check class="size-4" />
            </template>
            {{ t('fleetTeams.detail.checkTeam') }}
          </ZButton>
          <ZButton :disabled="busy || !workspaceId" @click="requestNormalize">
            <template #icon>
              <ShieldCheck class="size-4" />
            </template>
            {{ t('fleetTeams.detail.normalizeOwners') }}
          </ZButton>
          <ZButton type="danger" variant="plain" :disabled="busy || !workspaceId" @click="requestClear">
            <template #icon>
              <Trash2 class="size-4" />
            </template>
            {{ t('fleetTeams.detail.clearMembers') }}
          </ZButton>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 rounded-z bg-z-fill-tertiary px-3.5 py-2.5">
        <span class="text-z-sm text-z-text-secondary">
          {{ t('fleetTeams.detail.selectedCount', { count: selectedRows.length }) }}
          <template v-if="selectedPendingInviteCount">
            · {{ t('fleetTeams.detail.pendingInvitesSelected', { count: selectedPendingInviteCount }) }}
          </template>
        </span>
        <div class="flex flex-wrap items-center gap-2">
          <ZButton
            size="small"
            :disabled="busy || !selectedPromotableIds.length"
            @click="requestPromoteSelected"
          >
            <template #icon>
              <UserRoundCheck class="size-4" />
            </template>
            {{ t('fleetTeams.detail.promoteMembers', { count: selectedPromotableIds.length }) }}
          </ZButton>
          <ZButton
            size="small"
            type="danger"
            variant="plain"
            :disabled="busy || !selectedRemovalTargets.length"
            @click="requestRemoveSelected"
          >
            <template #icon>
              <UserMinus class="size-4" />
            </template>
            {{ t('fleetTeams.detail.removeSelected', { count: selectedRemovalTargets.length }) }}
          </ZButton>
        </div>
      </div>

      <div class="h-[26rem] min-h-0">
        <ZTable
          class="h-full"
          :columns="fleetTeamMemberColumns"
          :data="memberRows"
          row-key="key"
          :selected-row-keys="selectedRowKeys"
          :loading="loading"
          :empty-text="t('fleetTeams.detail.noMembers')"
        >
          <template #header-selection>
            <ZCheckbox
              :model-value="allSelected"
              :indeterminate="indeterminate"
              :disabled="!selectableKeys.length || busy"
              :aria-label="t('fleetTeams.detail.selectAllMembers')"
              @update:model-value="toggleAll"
            />
          </template>
          <template #selection="{ row }">
            <ZCheckbox
              :model-value="selectedKeys.has(row.key)"
              :disabled="!row.selectable || busy"
              :aria-label="t('fleetTeams.detail.selectMember', { email: row.email || row.key })"
              @update:model-value="toggleRow(row.key)"
            />
          </template>
          <template #email="{ row }">
            <div class="grid min-w-0 gap-0.5">
              <div class="flex min-w-0 items-center gap-1.5">
                <strong class="truncate text-z-sm text-z-text">{{ row.email || row.key }}</strong>
                <ZTag v-if="row.fixedPrimary" type="info" class="shrink-0 whitespace-nowrap">
                  {{ t('fleetTeams.detail.fixedPrimary') }}
                </ZTag>
              </div>
              <span class="truncate text-z-xs text-z-text-tertiary">
                <template v-if="row.isMother">{{ t('fleetTeams.gateway.roles.mother') }} · </template>
                <template v-if="row.quotaLocal">{{ t('fleetTeams.memberStatus.localQuota') }} · </template>
                {{ row.isLocalChild ? t('fleetTeams.local.local') : t('fleetTeams.local.remote') }}<template v-if="row.name && row.name !== row.email"> · {{ row.name }}</template>
              </span>
            </div>
          </template>
          <template #role="{ row }">
            <span v-if="row.pendingInvite">—</span>
            <ZTag v-else :type="row.role === 'owner' ? 'primary' : 'default'">
              {{ row.role === 'owner' ? t('fleetTeams.roles.owner') : t('fleetTeams.roles.member') }}
            </ZTag>
          </template>
          <template #seatType="{ row }">
            <span class="text-z-xs text-z-text-secondary">{{ row.seatType ? seatTypeLabel(row.seatType) : '—' }}</span>
          </template>
          <template #joinedAt="{ row }">
            <span class="text-z-xs text-z-text-secondary">
              {{ formatFleetTeamDateTime(row.joinedAt, locale) || '—' }}
            </span>
          </template>
          <template #quota5h="{ row }">
            <div class="grid gap-1">
              <span class="font-mono text-z-xs tabular-nums" :class="quotaClass(row.quota5h)">
                <ZPopover v-if="!row.quotaLocal && row.quota5h !== null && row.gateway?.quota5h" trigger="hover-click" placement="top">
                  <template #reference>
                    <button type="button" class="cursor-help border-0 bg-transparent p-0">{{ quotaText(row.quota5h) }}</button>
                  </template>
                  <div>{{ t('fleetTeams.memberStatus.observed', { time: formatFleetTeamDateTime(row.gateway.quotaRefreshedAt, locale) }) }}</div>
                  <div>{{ t('fleetTeams.memberStatus.reset', { time: formatFleetTeamDateTime(row.gateway.quota5h.resetAt, locale) }) }}</div>
                </ZPopover>
                <template v-else>{{ quotaText(row.quota5h) }}</template>
              </span>
              <span class="h-1 overflow-hidden rounded-full bg-z-fill-tertiary">
                <span
                  class="block h-full rounded-full"
                  :class="quotaBarClass(row.quota5h)"
                  :style="{ width: `${fleetTeamPercent(row.quota5h) ?? 0}%` }"
                />
              </span>
            </div>
          </template>
          <template #quota7d="{ row }">
            <div class="grid gap-1">
              <span class="font-mono text-z-xs tabular-nums" :class="quotaClass(row.quota7d)">
                <ZPopover v-if="!row.quotaLocal && row.quota7d !== null && row.gateway?.quota7d" trigger="hover-click" placement="top">
                  <template #reference>
                    <button type="button" class="cursor-help border-0 bg-transparent p-0">{{ quotaText(row.quota7d) }}</button>
                  </template>
                  <div>{{ t('fleetTeams.memberStatus.observed', { time: formatFleetTeamDateTime(row.gateway.quotaRefreshedAt, locale) }) }}</div>
                  <div>{{ t('fleetTeams.memberStatus.reset', { time: formatFleetTeamDateTime(row.gateway.quota7d.resetAt, locale) }) }}</div>
                </ZPopover>
                <template v-else>{{ quotaText(row.quota7d) }}</template>
              </span>
              <span class="h-1 overflow-hidden rounded-full bg-z-fill-tertiary">
                <span
                  class="block h-full rounded-full"
                  :class="quotaBarClass(row.quota7d)"
                  :style="{ width: `${fleetTeamPercent(row.quota7d) ?? 0}%` }"
                />
              </span>
            </div>
          </template>
          <template #membership="{ row }">
            <ZTag :type="row.pendingInvite ? 'info' : 'default'">
              {{ row.pendingInvite ? t('fleetTeams.memberStatus.invitePending') : t(snapshot || row.gateway?.workspaceMismatch ? 'fleetTeams.memberStatus.snapshot' : 'fleetTeams.memberStatus.inTeam') }}
            </ZTag>
          </template>
          <template #status="{ row }">
            <ZPopover v-if="row.availability.reason" trigger="hover-click" placement="top">
              <template #reference>
                <button type="button" class="cursor-help border-0 bg-transparent p-0">
                  <ZTag :type="row.availability.type">
                    {{ row.availability.label }}
                  </ZTag>
                </button>
              </template>
              <div class="max-w-72 wrap-break-word text-z-sm">
                {{ row.availability.reason }}
              </div>
            </ZPopover>
            <ZTag v-else :type="row.availability.type">
              {{ row.availability.label }}
            </ZTag>
            <ZTag
              v-if="row.gatewayRelease"
              type="warning"
              :title="gatewayReleaseMessage(row.gatewayRelease) || undefined"
            >
              {{ gatewayReleaseLabel(row.gatewayRelease) }}
            </ZTag>
          </template>
          <template #gateway="{ row }">
            <div v-if="gatewayGroupNames(row.gateway).length" class="flex min-w-0 flex-wrap gap-1">
              <ZTag v-for="name in gatewayGroupNames(row.gateway)" :key="name" type="default">
                {{ name }}
              </ZTag>
            </div>
            <span v-else class="text-z-text-quaternary">—</span>
          </template>
          <template #actions="{ row }">
            <div class="flex items-center gap-0.5">
              <ZIconButton
                size="small"
                :aria-label="t('fleetTeams.detail.promoteOne', { email: row.email || row.key })"
                :disabled="busy || !row.canPromote"
                @click="requestPromoteOne(row)"
              >
                <UserRoundCheck class="size-3.5 text-z-link" />
              </ZIconButton>
              <ZIconButton
                size="small"
                :aria-label="t('fleetTeams.detail.cancelInviteFor', { email: row.email || row.key })"
                :disabled="busy || !row.canCancelInvite"
                @click="requestCancelInvite(row)"
              >
                <MailX class="size-3.5 text-z-warning" />
              </ZIconButton>
              <ZIconButton
                size="small"
                :aria-label="t('fleetTeams.detail.removeMemberFor', { email: row.email || row.key })"
                :disabled="busy || !row.canRemove"
                @click="requestRemoveOne(row)"
              >
                <UserMinus class="size-3.5 text-z-error" />
              </ZIconButton>
            </div>
          </template>
        </ZTable>
      </div>
    </div>

    <template #footer>
      <ZButton @click="open = false">
        {{ t('common.actions.close') }}
      </ZButton>
    </template>
  </ZDialog>

  <ZConfirmDialog
    v-model="confirmOpen"
    :title="pendingConfirm?.title || ''"
    :description="pendingConfirm?.description"
    :destructive="pendingConfirm?.destructive"
    :confirm-text="pendingConfirm?.confirmText"
    :loading="busy"
    @confirm="confirmAction"
  />
</template>
