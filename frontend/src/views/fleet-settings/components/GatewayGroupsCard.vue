<script setup lang="ts">
import type { SelectOption } from '@codex-proxy/ui'
import type {
  FleetSettingsGateway,
  FleetSettingsGatewayGroupsResult,
  FleetSettingsGatewayMigrateResult,
  FleetSettingsGatewayResolved,
  FleetSettingsGatewayRole,
  FleetSettingsGatewayState,
  FleetSettingsTeamJob,
} from '@/api'
import {
  ZButton,
  ZCard,
  ZFormItem,
  ZInputNumber,
  ZSelect,
  ZTag,
} from '@codex-proxy/ui'
import { RefreshCw, Save } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  overview: FleetSettingsGatewayGroupsResult | null
  groupsLoading: boolean
  groupsError: string
  state: FleetSettingsGatewayState | null
  saving: boolean
  dirty: boolean
  disabled: boolean
  error: string
  conflict: boolean
  migrateJob: FleetSettingsTeamJob<FleetSettingsGatewayMigrateResult> | null
  migrateStarting: boolean
  migrateCancelling: boolean
  migrateError: string
}>()

const emit = defineEmits<{
  save: []
  refreshGroups: []
  migrate: []
  cancelMigration: []
}>()

const GROUP_KEYS = {
  pool: 'poolGroupId',
  member: 'memberGroupId',
  mother: 'motherGroupId',
} as const

const { t } = useI18n({ useScope: 'global' })
const settings = defineModel<FleetSettingsGateway>('settings', { required: true })

function groupOptions(role: FleetSettingsGatewayRole): SelectOption<string>[] {
  const defaultName = props.overview?.defaults[role] || ''
  const groups = props.overview?.groups || []
  return [
    {
      label: defaultName
        ? t('fleetSettings.gateway.defaultOption', { name: defaultName })
        : t('fleetSettings.gateway.defaultOptionUnknown'),
      value: '',
    },
    ...groups.map(group => ({
      label: group.enabled === false
        ? t('fleetSettings.gateway.groupDisabled', { name: group.name || group.id })
        : group.name || group.id,
      value: group.id,
      description: group.id,
    })),
  ]
}

function groupValue(role: FleetSettingsGatewayRole) {
  return settings.value[GROUP_KEYS[role]] ?? ''
}

function setGroup(role: FleetSettingsGatewayRole, value: string | number | undefined) {
  const next = value === undefined || value === null
    ? ''
    : String(value)
  settings.value[GROUP_KEYS[role]] = next || null
}

function resolvedGroup(role: FleetSettingsGatewayRole): FleetSettingsGatewayResolved | null {
  return props.overview?.resolved[role] ?? null
}

const migrateActive = computed(() => {
  const status = props.migrateJob?.status
  return status === 'queued' || status === 'running'
})

const migrateStatus = computed(() => {
  const job = props.migrateJob
  if (!job)
    return null
  if (job.status === 'queued') {
    return {
      label: t('fleetSettings.gateway.migrateQueued'),
      type: 'default' as const,
    }
  }
  if (job.status === 'running') {
    return {
      label: t('fleetSettings.gateway.migrateRunning'),
      type: 'warning' as const,
    }
  }
  if (job.status === 'failed') {
    return {
      label: t('fleetSettings.gateway.migrateFailed'),
      type: 'danger' as const,
    }
  }
  if (job.partial) {
    return {
      label: t('fleetSettings.gateway.migratePartial'),
      type: 'warning' as const,
    }
  }
  return {
    label: t('fleetSettings.gateway.migrateDone'),
    type: 'success' as const,
  }
})

const progressPercent = computed(() => {
  const total = Number(props.migrateJob?.progress?.total) || 0
  const done = Number(props.migrateJob?.progress?.done) || 0
  if (total <= 0)
    return null
  return Math.min(100, Math.max(0, Math.round((done / total) * 100)))
})

const progressMessage = computed(() => props.migrateJob?.progress?.message || '')

const migrateMessage = computed(() => {
  const job = props.migrateJob
  if (!job || migrateActive.value)
    return ''
  return job.result?.message || job.error || ''
})

const migrateDisabled = computed(() => (
  props.disabled || props.migrateStarting || migrateActive.value
))
</script>

<template>
  <ZCard
    :title="t('fleetSettings.gateway.title')"
    :description="t('fleetSettings.gateway.description')"
    class="@container"
  >
    <template #actions>
      <div class="flex flex-wrap items-center gap-2">
        <ZButton
          variant="plain"
          :loading="groupsLoading"
          :disabled="disabled"
          @click="emit('refreshGroups')"
        >
          <template #icon>
            <RefreshCw
              class="size-4"
              :class="{ 'animate-spin motion-reduce:animate-none': groupsLoading }"
            />
          </template>
          {{ t('fleetSettings.gateway.refreshGroups') }}
        </ZButton>
        <ZButton
          type="primary"
          :loading="saving"
          :disabled="disabled || !dirty || conflict"
          @click="emit('save')"
        >
          <template #icon>
            <Save class="size-4" />
          </template>
          {{ t('common.actions.save') }}
        </ZButton>
      </div>
    </template>

    <p
      v-if="error"
      class="mb-4 mt-0 rounded-z bg-z-error-container px-3 py-2 text-z-sm text-z-error-on-container"
      role="alert"
    >
      {{ error }}
    </p>
    <p
      v-if="groupsError"
      class="mb-4 mt-0 rounded-z bg-z-error-container px-3 py-2 text-z-sm text-z-error-on-container"
      role="alert"
    >
      {{ groupsError }}
    </p>
    <p
      v-if="conflict"
      class="mb-4 mt-0 rounded-z bg-z-warning-container px-3 py-2 text-z-sm text-z-warning-on-container"
      role="alert"
    >
      {{ t('fleetSettings.gateway.groupConflict') }}
    </p>

    <div class="grid gap-4 @4xl:grid-cols-3">
      <section class="grid content-start gap-3 rounded-z border border-z-border bg-z-bg-container p-4">
        <div>
          <h3 class="m-0 text-z font-heavy text-z-text">
            {{ t('fleetSettings.gateway.poolTitle') }}
          </h3>
          <p class="mt-1 mb-0 text-z-xs leading-relaxed text-z-text-tertiary">
            {{ t('fleetSettings.gateway.poolHelp') }}
          </p>
        </div>
        <ZFormItem :show-message="false" :label="t('fleetSettings.gateway.groupLabel')">
          <ZSelect
            :model-value="groupValue('pool')"
            :options="groupOptions('pool')"
            filterable
            :disabled="disabled"
            :loading="groupsLoading"
            :aria-label="t('fleetSettings.gateway.poolTitle')"
            @update:model-value="setGroup('pool', $event)"
          />
        </ZFormItem>
        <p class="m-0 text-z-xs leading-relaxed text-z-text-tertiary">
          <span v-if="resolvedGroup('pool')?.name">
            {{ t('fleetSettings.gateway.resolved', { name: resolvedGroup('pool')?.name }) }}
          </span>
          <span v-else-if="resolvedGroup('pool')?.error" class="text-z-error">
            {{ resolvedGroup('pool')?.error }}
          </span>
          <span v-else-if="groupsLoading">
            {{ t('fleetSettings.gateway.resolving') }}
          </span>
        </p>
      </section>

      <section class="grid content-start gap-3 rounded-z border border-z-border bg-z-bg-container p-4">
        <div>
          <h3 class="m-0 text-z font-heavy text-z-text">
            {{ t('fleetSettings.gateway.memberTitle') }}
          </h3>
          <p class="mt-1 mb-0 text-z-xs leading-relaxed text-z-text-tertiary">
            {{ t('fleetSettings.gateway.memberHelp') }}
          </p>
        </div>
        <ZFormItem :show-message="false" :label="t('fleetSettings.gateway.groupLabel')">
          <ZSelect
            :model-value="groupValue('member')"
            :options="groupOptions('member')"
            filterable
            :disabled="disabled"
            :loading="groupsLoading"
            :aria-label="t('fleetSettings.gateway.memberTitle')"
            @update:model-value="setGroup('member', $event)"
          />
        </ZFormItem>
        <p class="m-0 text-z-xs leading-relaxed text-z-text-tertiary">
          <span v-if="resolvedGroup('member')?.name">
            {{ t('fleetSettings.gateway.resolved', { name: resolvedGroup('member')?.name }) }}
          </span>
          <span v-else-if="resolvedGroup('member')?.error" class="text-z-error">
            {{ resolvedGroup('member')?.error }}
          </span>
          <span v-else-if="groupsLoading">
            {{ t('fleetSettings.gateway.resolving') }}
          </span>
        </p>
        <div class="grid grid-cols-2 gap-3">
          <ZFormItem :show-message="false" :label="t('fleetSettings.gateway.concurrency')">
            <ZInputNumber
              v-model="settings.member.concurrencyLimit"
              :min="1"
              :max="100"
              :step="1"
              :precision="0"
              :disabled="disabled"
              :unit="t('fleetSettings.units.accounts')"
            />
          </ZFormItem>
          <ZFormItem :show-message="false" :label="t('fleetSettings.gateway.weight')">
            <ZInputNumber
              v-model="settings.member.weight"
              :min="1"
              :max="100"
              :step="1"
              :precision="0"
              :disabled="disabled"
            />
          </ZFormItem>
        </div>
      </section>

      <section class="grid content-start gap-3 rounded-z border border-z-border bg-z-bg-container p-4">
        <div>
          <h3 class="m-0 text-z font-heavy text-z-text">
            {{ t('fleetSettings.gateway.motherTitle') }}
          </h3>
          <p class="mt-1 mb-0 text-z-xs leading-relaxed text-z-text-tertiary">
            {{ t('fleetSettings.gateway.motherHelp') }}
          </p>
        </div>
        <ZFormItem :show-message="false" :label="t('fleetSettings.gateway.groupLabel')">
          <ZSelect
            :model-value="groupValue('mother')"
            :options="groupOptions('mother')"
            filterable
            :disabled="disabled"
            :loading="groupsLoading"
            :aria-label="t('fleetSettings.gateway.motherTitle')"
            @update:model-value="setGroup('mother', $event)"
          />
        </ZFormItem>
        <p class="m-0 text-z-xs leading-relaxed text-z-text-tertiary">
          <span v-if="resolvedGroup('mother')?.name">
            {{ t('fleetSettings.gateway.resolved', { name: resolvedGroup('mother')?.name }) }}
          </span>
          <span v-else-if="resolvedGroup('mother')?.error" class="text-z-error">
            {{ resolvedGroup('mother')?.error }}
          </span>
          <span v-else-if="groupsLoading">
            {{ t('fleetSettings.gateway.resolving') }}
          </span>
        </p>
        <div class="grid grid-cols-2 gap-3">
          <ZFormItem :show-message="false" :label="t('fleetSettings.gateway.concurrency')">
            <ZInputNumber
              v-model="settings.mother.concurrencyLimit"
              :min="1"
              :max="100"
              :step="1"
              :precision="0"
              :disabled="disabled"
              :unit="t('fleetSettings.units.accounts')"
            />
          </ZFormItem>
          <ZFormItem :show-message="false" :label="t('fleetSettings.gateway.weight')">
            <ZInputNumber
              v-model="settings.mother.weight"
              :min="1"
              :max="100"
              :step="1"
              :precision="0"
              :disabled="disabled"
            />
          </ZFormItem>
        </div>
      </section>
    </div>

    <section class="mt-4 rounded-z border border-z-border bg-z-bg-container p-4">
      <h3 class="m-0 text-z font-heavy text-z-text">
        {{ t('fleetSettings.gateway.stateTitle') }}
      </h3>
      <div class="mt-2 flex flex-wrap items-center gap-2">
        <ZTag size="small" type="default">
          {{ t('fleetSettings.gateway.poolCount', { count: state?.pool ?? 0 }) }}
        </ZTag>
        <ZTag size="small" type="success">
          {{ t('fleetSettings.gateway.readyCount', { count: state?.ready ?? 0 }) }}
        </ZTag>
      </div>

      <div
        v-if="state && state.legacy > 0"
        class="mt-3 rounded-z border border-z-border bg-z-fill-quaternary p-3"
      >
        <div class="flex flex-wrap items-center justify-between gap-3">
          <div class="min-w-0">
            <strong class="block text-z-sm font-heavy text-z-text">
              {{ t('fleetSettings.gateway.legacyCount', { count: state.legacy }) }}
            </strong>
            <p class="mt-1 mb-0 text-z-xs leading-relaxed text-z-text-tertiary">
              {{ t('fleetSettings.gateway.legacyNote') }}
            </p>
          </div>
          <ZButton
            type="primary"
            size="small"
            :loading="migrateStarting"
            :disabled="migrateDisabled"
            @click="emit('migrate')"
          >
            {{ t('fleetSettings.gateway.migrate') }}
          </ZButton>
        </div>
      </div>

      <div v-if="migrateJob" class="mt-3 grid gap-2">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-2">
            <ZTag v-if="migrateStatus" :type="migrateStatus.type" size="small">
              {{ migrateStatus.label }}
            </ZTag>
            <span class="text-z-sm text-z-text-secondary">
              {{ progressMessage }}
            </span>
          </div>
          <div class="flex items-center gap-2">
            <span
              v-if="progressPercent !== null"
              class="shrink-0 font-mono text-z-xs text-z-text-tertiary tabular-nums"
            >
              {{ t('fleetSettings.gateway.migrateProgress', {
                done: migrateJob.progress?.done ?? 0,
                total: migrateJob.progress?.total ?? 0,
              }) }}
            </span>
            <ZButton
              v-if="migrateActive"
              size="small"
              variant="plain"
              :loading="migrateCancelling"
              :disabled="migrateCancelling || migrateJob.cancelRequested === true"
              @click="emit('cancelMigration')"
            >
              {{ migrateCancelling
                ? t('fleetSettings.gateway.migrateCancelling')
                : t('fleetSettings.gateway.cancelMigration') }}
            </ZButton>
          </div>
        </div>
        <div v-if="progressPercent !== null" class="h-1.5 overflow-hidden rounded-full bg-z-fill-tertiary">
          <span
            class="block h-full rounded-full bg-z-primary transition-[width]"
            :style="{ width: `${progressPercent}%` }"
          />
        </div>
        <p
          v-if="migrateMessage"
          class="m-0 rounded-z-sm px-3 py-2 text-z-sm"
          :class="migrateJob.status === 'failed'
            ? 'bg-z-error-container text-z-error-on-container'
            : 'bg-z-fill-tertiary text-z-text-secondary'"
          role="status"
        >
          {{ migrateMessage }}
        </p>
      </div>

      <p
        v-if="migrateError"
        class="mt-3 mb-0 rounded-z bg-z-error-container px-3 py-2 text-z-sm text-z-error-on-container"
        role="alert"
      >
        {{ migrateError }}
      </p>
    </section>
  </ZCard>
</template>
