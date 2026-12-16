<script setup lang="ts">
import type { SelectOption } from '@codex-proxy/ui'
import type {
  FleetSettingsGateway,
  FleetSettingsGatewayGroupsResult,
  FleetSettingsGatewayResolved,
  FleetSettingsGatewayRole,
} from '@/api'
import {
  ZButton,
  ZCard,
  ZFormItem,
  ZInputNumber,
  ZSelect,
} from '@codex-proxy/ui'
import { RefreshCw, Save } from '@lucide/vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  overview: FleetSettingsGatewayGroupsResult | null
  groupsLoading: boolean
  groupsError: string
  saving: boolean
  dirty: boolean
  disabled: boolean
  error: string
  conflict: boolean
}>()

const emit = defineEmits<{
  save: []
  refreshGroups: []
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
  </ZCard>
</template>
