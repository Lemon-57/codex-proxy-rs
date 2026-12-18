<script setup lang="ts">
import type { FleetTeamJob } from '@/api'

import { ZButton, ZDialog, ZEmpty, ZScrollbar, ZTag } from '@codex-proxy/ui'
import { CheckCircle2, CircleAlert, Clock3, LoaderCircle, RefreshCw, TriangleAlert } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { formatFleetTeamDateTime } from '../utils/format'
import { isSkippedManagementJob, refillBatchCounts, skippedManagementJobCount } from '../utils/teams'

const props = defineProps<{
  jobs: FleetTeamJob[]
  loading: boolean
  activeCount: number
  cancellingIds: Set<string>
}>()

const emit = defineEmits<{
  refresh: []
  cancel: [id: string]
}>()

const { t, locale } = useI18n({ useScope: 'global' })
const open = defineModel<boolean>({ required: true })

const visibleJobs = computed(() => props.jobs.slice(0, 50))

// 排队中的任务都能取消；执行中的只有批量任务会在两项之间停下
function canCancel(job: FleetTeamJob) {
  return job.status === 'queued' || (job.status === 'running' && job.cancellable === true)
}

function isPartialJob(job: FleetTeamJob) {
  if (isSkippedManagementJob(job))
    return true
  const result = asRecord(job.result)
  const counts = refillBatchCounts(job)
  return job.partial || result?.status === 'partial' || Boolean(counts && (counts.skipped || counts.partial || counts.failed))
}

function statusMeta(job: FleetTeamJob) {
  const result = asRecord(job.result)
  if (isSkippedManagementJob(job) || result?.skipped === true || result?.code === 'management_unavailable') {
    return {
      label: t('fleetTeams.jobs.skipped'),
      type: 'warning' as const,
    }
  }
  switch (job.status) {
    case 'queued':
      return {
        label: t('fleetTeams.jobs.queued'),
        type: 'info' as const,
      }
    case 'running':
      return {
        label: t('fleetTeams.jobs.running'),
        type: 'primary' as const,
      }
    case 'done':
      if (isPartialJob(job)) {
        return {
          label: t('fleetTeams.jobs.partial'),
          type: 'warning' as const,
        }
      }
      return {
        label: t('fleetTeams.jobs.done'),
        type: 'success' as const,
      }
    case 'failed':
      return {
        label: t('fleetTeams.jobs.failed'),
        type: 'danger' as const,
      }
    default:
      return { label: job.status || t('common.values.unknown'), type: 'default' as const }
  }
}

function progressPercent(job: FleetTeamJob) {
  const total = Number(job.progress?.total) || 0
  const done = Number(job.progress?.done) || 0
  if (total <= 0)
    return null
  return Math.min(100, Math.max(0, done / total * 100))
}

function jobError(job: FleetTeamJob) {
  if (isSkippedManagementJob(job))
    return ''
  return job.error || job.result?.message || ''
}

function jobMessage(job: FleetTeamJob) {
  const counts = refillBatchCounts(job)
  if (counts)
    return t('fleetTeams.jobs.refillSummary', counts)
  if (isSkippedManagementJob(job)) {
    const skippedCount = skippedManagementJobCount(job)
    return skippedCount !== null && skippedCount > 0
      ? t('fleetTeams.jobs.skippedManagementTeamsReason', { count: skippedCount })
      : t('fleetTeams.jobs.skippedManagementReason')
  }
  if ((job.kind === 'check' || job.kind === 'check-all') && job.result?.message)
    return job.result.message
  if (job.progress?.message)
    return job.progress.message
  if (job.status === 'failed')
    return t('fleetTeams.jobs.failed')
  if (job.status === 'done' && isPartialJob(job))
    return job.error || job.result?.message || t('fleetTeams.jobs.partial')
  return job.result?.message || t('fleetTeams.jobs.waiting')
}

type DetailRecord = Record<string, unknown>

function asRecord(value: unknown): DetailRecord | null {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as DetailRecord
    : null
}

function detailItemText(value: unknown) {
  if (typeof value === 'string')
    return value.trim()
  if (typeof value === 'number' || typeof value === 'boolean')
    return String(value)
  const record = asRecord(value)
  if (!record)
    return ''
  const parts = [
    ...[
      'email',
      'name',
      'id',
      'motherId',
      'childId',
      'team',
    ]
      .map((key) => {
        const field = record[key]
        return typeof field === 'string'
          ? field.trim()
          : ''
      }),
    failurePhaseLabel(record.phase),
    ...[
      'reason',
      'message',
      'gatewayError',
      'resolution',
      'code',
    ]
      .map((key) => {
        const field = record[key]
        return typeof field === 'string'
          ? field.trim()
          : ''
      }),
  ].filter(Boolean)
  const unique = new Set(parts)
  return [...unique].join(' · ')
}

function failurePhaseLabel(value: unknown) {
  if (typeof value !== 'string')
    return ''
  const phase = value.trim()
  switch (phase) {
    case 'accepted_pending_sync':
      return t('fleetTeams.jobs.phases.acceptedPendingSync')
    case 'approval_pending':
      return t('fleetTeams.jobs.phases.approvalPending')
    case 'approval_unknown':
      return t('fleetTeams.jobs.phases.approvalUnknown')
    case 'free_auth':
      return t('fleetTeams.jobs.phases.freeAuth')
    case 'gateway':
      return t('fleetTeams.jobs.phases.gateway')
    case 'invite':
      return t('fleetTeams.jobs.phases.invite')
    case 'invite_accept':
      return t('fleetTeams.jobs.phases.inviteAccept')
    case 'join':
      return t('fleetTeams.jobs.phases.join')
    case 'kick':
      return t('fleetTeams.jobs.phases.kick')
    case 'mother':
      return t('fleetTeams.jobs.phases.mother')
    case 'owner':
      return t('fleetTeams.jobs.phases.owner')
    case 'owner_role':
      return t('fleetTeams.jobs.phases.ownerRole')
    case 'owner_role_retry':
      return t('fleetTeams.jobs.phases.ownerRoleRetry')
    case 'pool':
      return t('fleetTeams.jobs.phases.pool')
    case 'refill':
      return t('fleetTeams.jobs.phases.refill')
    case 'request':
      return t('fleetTeams.jobs.phases.request')
    case 'seat_assignment':
      return t('fleetTeams.jobs.phases.seatAssignment')
    case 'seat_capacity':
      return t('fleetTeams.jobs.phases.seatCapacity')
    case 'seat_type_mismatch':
      return t('fleetTeams.jobs.phases.seatTypeMismatch')
    case 'subscription_sync':
      return t('fleetTeams.jobs.phases.subscriptionSync')
    case 'team_token':
      return t('fleetTeams.jobs.phases.teamToken')
    case 'workspace_token_retry':
      return t('fleetTeams.jobs.phases.workspaceTokenRetry')
    default:
      return phase
  }
}

const failureStatuses = new Set([
  'conflict',
  'failed',
  'ineligible',
  'not_started',
  'unknown',
  'verify_mismatch',
])

function isFailureRecord(record: DetailRecord) {
  return record.ok === false
    || record.banned === true
    || (typeof record.status === 'string' && failureStatuses.has(record.status))
}

function isGatewayFailureEntry(value: unknown) {
  const record = asRecord(value)
  if (!record)
    return null
  const gateway = asRecord(record.gateway)
  const gatewayError = typeof record.gatewayError === 'string'
    ? record.gatewayError.trim()
    : ''
  return gatewayError || gateway?.ok === false
    ? record
    : null
}

function hasFailureList(record: DetailRecord) {
  if ([
    'failed',
    'kickFailures',
    'joinFailures',
    'rotationLimitSkipped',
  ]
    .some(key => Array.isArray(record[key]) && (record[key] as unknown[]).length > 0)) {
    return true
  }
  const pendingRelease = asRecord(record.pendingRelease)
  if (pendingRelease && Array.isArray(pendingRelease.failed) && pendingRelease.failed.length > 0) {
    return true
  }
  if (Array.isArray(record.kicked) && record.kicked.some(item => isGatewayFailureEntry(item) !== null))
    return true
  return Array.isArray(record.removed)
    && record.removed.some(item => isGatewayFailureEntry(item) !== null)
}

function collectFailureDetails(
  value: unknown,
  output: string[],
  depth = 0,
) {
  if (depth > 3)
    return output
  const record = asRecord(value)
  if (!record)
    return output
  for (const key of [
    'failed',
    'kickFailures',
    'joinFailures',
    'rotationLimitSkipped',
  ]) {
    const items = record[key]
    if (!Array.isArray(items))
      continue
    for (const item of items) {
      const text = detailItemText(item)
      if (text)
        output.push(text)
    }
  }
  if (Array.isArray(record.removed)) {
    for (const item of record.removed) {
      if (!isGatewayFailureEntry(item))
        continue
      const text = detailItemText(item)
      if (text)
        output.push(text)
    }
  }
  if (Array.isArray(record.kicked)) {
    for (const item of record.kicked) {
      if (!isGatewayFailureEntry(item))
        continue
      const text = detailItemText(item)
      if (text)
        output.push(text)
    }
  }
  const pendingRelease = asRecord(record.pendingRelease)
  if (pendingRelease && Array.isArray(pendingRelease.failed)) {
    for (const item of pendingRelease.failed) {
      const text = detailItemText(item)
      if (text)
        output.push(text)
    }
  }
  for (const key of [
    'managerRecovery',
    'subscriptionResult',
    'membersResult',
    'poolError',
  ]) {
    const nested = asRecord(record[key])
    if (!nested || nested.ok !== false)
      continue
    if (key === 'subscriptionResult'
      && record.ok === true
      && (record.seatSource === 'cached' || nested.seatSource === 'cached')) {
      continue
    }
    const text = detailItemText(nested)
    if (text)
      output.push(text)
  }
  for (const key of ['results', 'teams']) {
    const items = record[key]
    if (!Array.isArray(items))
      continue
    for (const item of items) {
      const nested = asRecord(item)
      if (!nested)
        continue
      if (isFailureRecord(nested)) {
        const text = detailItemText(nested)
        if (text)
          output.push(text)
      }
      if (key === 'teams' && (isFailureRecord(nested) || hasFailureList(nested)))
        collectFailureDetails(nested, output, depth + 1)
      if (key === 'teams') {
        for (const nestedKey of ['checked', 'refilled']) {
          const child = asRecord(nested[nestedKey])
          if (child && hasFailureList(child))
            collectFailureDetails(child, output, depth + 1)
        }
      }
    }
  }
  return output
}

function collectSkippedDetails(
  value: unknown,
  output: string[],
  depth = 0,
) {
  if (depth > 3)
    return output
  const record = asRecord(value)
  if (!record)
    return output
  if (Array.isArray(record.skipped)) {
    for (const item of record.skipped) {
      const entry = asRecord(item)
      const text = entry?.motherId && entry.reason && String(entry.reason).endsWith('需要转移 Team')
        ? detailItemText({
            ...entry,
            reason: t('fleetTeams.status.managementInvalid'),
          })
        : detailItemText(item)
      if (text)
        output.push(text)
    }
  }
  for (const key of ['results', 'teams']) {
    const items = record[key]
    if (!Array.isArray(items))
      continue
    for (const item of items) {
      const nested = asRecord(item)
      if (!nested)
        continue
      collectSkippedDetails(nested, output, depth + 1)
      for (const nestedKey of ['checked', 'refilled']) {
        const child = asRecord(nested[nestedKey])
        if (child)
          collectSkippedDetails(child, output, depth + 1)
      }
    }
  }
  return output
}

function jobFailureDetails(job: FleetTeamJob) {
  if (!isPartialJob(job) && job.status !== 'failed')
    return []
  const details = collectFailureDetails(job.result, [])
  return Array.from(new Set(details))
}

function jobSkippedDetails(job: FleetTeamJob) {
  return Array.from(new Set(collectSkippedDetails(job.result, [])))
}
</script>

<template>
  <ZDialog
    v-model="open"
    :title="t('fleetTeams.jobs.title')"
    :description="t('fleetTeams.jobs.description')"
    width="56rem"
  >
    <div class="mb-3 flex flex-wrap items-center justify-between gap-3">
      <div class="flex flex-wrap items-center gap-2 text-z-sm text-z-text-secondary">
        <ZTag :type="activeCount > 0 ? 'primary' : 'default'">
          {{ t('fleetTeams.jobs.activeCount', { count: activeCount }) }}
        </ZTag>
        <span>{{ t('fleetTeams.jobs.recentCount', { count: jobs.length }) }}</span>
      </div>
      <ZButton variant="plain" :loading="loading" @click="emit('refresh')">
        <template #icon>
          <RefreshCw class="size-4" :class="{ 'animate-spin motion-reduce:animate-none': loading }" />
        </template>
        {{ t('common.actions.refresh') }}
      </ZButton>
    </div>

    <ZEmpty
      v-if="!visibleJobs.length && !loading"
      :title="t('fleetTeams.jobs.emptyTitle')"
      :description="t('fleetTeams.jobs.emptyDescription')"
    />

    <ZScrollbar v-else max-height="30rem">
      <div class="grid gap-2.5">
        <article
          v-for="job in visibleJobs"
          :key="job.id"
          class="grid gap-3 rounded-z border border-z-border bg-z-bg-elevated p-4"
        >
          <div class="flex min-w-0 flex-wrap items-start justify-between gap-2">
            <div class="flex min-w-0 items-start gap-2.5">
              <LoaderCircle
                v-if="job.status === 'queued' || job.status === 'running'"
                class="mt-0.5 size-4 shrink-0 animate-spin text-z-primary motion-reduce:animate-none"
                aria-hidden="true"
              />
              <CheckCircle2
                v-else-if="job.status === 'done' && !isPartialJob(job)"
                class="mt-0.5 size-4 shrink-0 text-z-success"
                aria-hidden="true"
              />
              <TriangleAlert
                v-else-if="job.status === 'done' && isPartialJob(job)"
                class="mt-0.5 size-4 shrink-0 text-z-warning"
                aria-hidden="true"
              />
              <TriangleAlert
                v-else-if="isSkippedManagementJob(job)"
                class="mt-0.5 size-4 shrink-0 text-z-warning"
                aria-hidden="true"
              />
              <CircleAlert
                v-else
                class="mt-0.5 size-4 shrink-0 text-z-error"
                aria-hidden="true"
              />
              <div class="min-w-0">
                <strong class="block wrap-break-word text-z text-z-text">{{ job.label || job.kind }}</strong>
                <span class="mt-0.5 block font-mono text-z-xs text-z-text-quaternary">{{ job.kind }}</span>
              </div>
            </div>
            <div class="flex shrink-0 items-center gap-2">
              <ZButton
                v-if="canCancel(job)"
                size="small"
                variant="plain"
                :loading="cancellingIds.has(job.id)"
                :disabled="job.cancelRequested === true"
                @click="emit('cancel', job.id)"
              >
                {{ job.cancelRequested ? t('fleetTeams.jobs.cancelling') : t('fleetTeams.jobs.cancel') }}
              </ZButton>
              <ZTag :type="statusMeta(job).type">
                {{ statusMeta(job).label }}
              </ZTag>
            </div>
          </div>

          <div class="grid gap-1.5">
            <div class="flex items-center justify-between gap-3 text-z-sm">
              <span class="min-w-0 wrap-break-word text-z-text-secondary">
                {{ jobMessage(job) }}
              </span>
              <span v-if="progressPercent(job) !== null" class="shrink-0 font-mono text-z-xs text-z-text-tertiary tabular-nums">
                {{ job.progress?.done ?? 0 }} / {{ job.progress?.total ?? 0 }}
              </span>
            </div>
            <div v-if="progressPercent(job) !== null" class="h-1.5 overflow-hidden rounded-full bg-z-fill-tertiary">
              <span
                class="block h-full rounded-full bg-z-primary transition-[width]"
                :style="{ width: `${progressPercent(job)}%` }"
              />
            </div>
          </div>

          <div
            v-if="jobError(job) || jobFailureDetails(job).length"
            class="rounded-z-sm px-3 py-2 text-z-sm"
            :class="isPartialJob(job)
              ? 'bg-z-warning-container text-z-warning-on-container'
              : 'bg-z-error-container text-z-error-on-container'"
            role="alert"
          >
            <p v-if="jobError(job)" class="m-0 wrap-break-word">
              {{ jobError(job) }}
            </p>
            <div
              v-if="jobFailureDetails(job).length"
              :class="jobError(job) ? 'mt-2 border-t border-current/20 pt-2' : ''"
            >
              <span class="block text-z-xs font-emphasis">
                {{ t('fleetTeams.jobs.failureDetails') }}
              </span>
              <ul class="mt-1 mb-0 grid list-disc gap-1 pl-4 text-z-xs">
                <li
                  v-for="(detail, index) in jobFailureDetails(job)"
                  :key="`${job.id}:failure:${index}`"
                  class="wrap-break-word"
                >
                  {{ detail }}
                </li>
              </ul>
            </div>
          </div>

          <div
            v-if="jobSkippedDetails(job).length"
            class="rounded-z-sm bg-z-fill-quaternary px-3 py-2 text-z-sm text-z-text-secondary"
          >
            <span class="block text-z-xs font-emphasis">
              {{ t('fleetTeams.jobs.skippedDetails') }}
            </span>
            <ul class="mt-1 mb-0 grid list-disc gap-1 pl-4 text-z-xs">
              <li
                v-for="(detail, index) in jobSkippedDetails(job)"
                :key="`${job.id}:skipped:${index}`"
                class="wrap-break-word"
              >
                {{ detail }}
              </li>
            </ul>
          </div>

          <div class="flex flex-wrap gap-x-4 gap-y-1 text-z-xs text-z-text-tertiary">
            <span class="inline-flex items-center gap-1">
              <Clock3 class="size-3" aria-hidden="true" />
              {{ t('fleetTeams.jobs.created', {
                time: formatFleetTeamDateTime(job.createdAt, locale, true) || '—',
              }) }}
            </span>
            <span>
              {{ t('fleetTeams.jobs.started', {
                time: formatFleetTeamDateTime(job.startedAt, locale, true) || '—',
              }) }}
            </span>
            <span>
              {{ t('fleetTeams.jobs.finished', {
                time: formatFleetTeamDateTime(job.finishedAt, locale, true) || '—',
              }) }}
            </span>
          </div>
        </article>
      </div>
    </ZScrollbar>

    <template #footer>
      <ZButton @click="open = false">
        {{ t('common.actions.close') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
