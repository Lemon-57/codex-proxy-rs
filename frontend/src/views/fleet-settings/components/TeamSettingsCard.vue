<script setup lang="ts">
import type { FleetSettingsTeamSettings } from '@/api'
import {
  ZButton,
  ZCard,
  ZFormItem,
  ZInputNumber,
  ZSegmented,
  ZSwitch,
} from '@codex-proxy/ui'
import { Save } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { kickWindowOptions } from '../constants'

defineProps<{
  saving: boolean
  dirty: boolean
  disabled: boolean
  error: string
  activation: boolean
  activationAvailable: boolean
  activationSaving: boolean
  activationError: string
}>()

const emit = defineEmits<{
  save: []
  toggleActivation: [enabled: boolean]
}>()

const { t } = useI18n({ useScope: 'global' })
const settings = defineModel<FleetSettingsTeamSettings>('settings', { required: true })

const kickWindowHelp = computed(() => (
  settings.value.kickWindow === 'time'
    ? t('fleetSettings.team.kickWindowTimeHelp', { hours: settings.value.kickAfterHours })
    : t('fleetSettings.team.kickWindowQuotaHelp')
))

function setKickWindow(value: string) {
  if (value === '5h' || value === '7d' || value === 'time')
    settings.value.kickWindow = value
}
</script>

<template>
  <ZCard
    :title="t('fleetSettings.team.title')"
    :description="t('fleetSettings.team.description')"
    class="@container"
  >
    <template #actions>
      <ZButton
        type="primary"
        :loading="saving"
        :disabled="disabled || !dirty"
        @click="emit('save')"
      >
        <template #icon>
          <Save class="size-4" />
        </template>
        {{ t('common.actions.save') }}
      </ZButton>
    </template>

    <p
      v-if="error"
      class="mb-4 mt-0 rounded-z bg-z-error-container px-3 py-2 text-z-sm text-z-error-on-container"
      role="alert"
    >
      {{ error }}
    </p>
    <p
      v-if="activationError"
      class="mb-4 mt-0 rounded-z bg-z-error-container px-3 py-2 text-z-sm text-z-error-on-container"
      role="alert"
    >
      {{ activationError }}
    </p>

    <div class="mb-5 flex flex-wrap items-center justify-between gap-3 rounded-z border border-z-border bg-z-bg-container p-4">
      <div class="min-w-0">
        <strong class="block text-z font-heavy text-z-text">
          {{ t('fleetSettings.team.backgroundAutomation') }}
        </strong>
        <span class="mt-1 block text-z-sm text-z-text-tertiary">
          {{ t('fleetSettings.team.backgroundAutomationHelp') }}
        </span>
      </div>
      <ZSwitch
        :model-value="activation"
        :disabled="disabled || activationSaving || !activationAvailable"
        :aria-label="t('fleetSettings.team.backgroundAutomation')"
        @update:model-value="emit('toggleActivation', $event)"
      />
    </div>

    <div class="grid gap-5 @4xl:grid-cols-2">
      <div class="grid gap-4 rounded-z border border-z-border bg-z-bg-container p-4">
        <h3 class="m-0 text-z-sm font-heavy text-z-text">
          {{ t('fleetSettings.team.automationTitle') }}
        </h3>
        <ZFormItem :show-message="false" :label="t('fleetSettings.team.autoRefill')" :description="t('fleetSettings.team.autoRefillHelp')">
          <ZSwitch
            v-model="settings.autoRefill"
            :disabled="disabled"
            :aria-label="t('fleetSettings.team.autoRefill')"
          />
        </ZFormItem>
        <ZFormItem :show-message="false" :label="t('fleetSettings.team.kickOnExhausted')" :description="t('fleetSettings.team.kickOnExhaustedHelp')">
          <ZSwitch
            v-model="settings.kickOnExhausted"
            :disabled="disabled"
            :aria-label="t('fleetSettings.team.kickOnExhausted')"
          />
        </ZFormItem>
        <ZFormItem :show-message="false" :label="t('fleetSettings.team.promoteJoined')" :description="t('fleetSettings.team.promoteJoinedHelp')">
          <ZSwitch
            v-model="settings.promoteJoinedAccounts"
            :disabled="disabled"
            :aria-label="t('fleetSettings.team.promoteJoined')"
          />
        </ZFormItem>
      </div>

      <div class="grid gap-4 rounded-z border border-z-border bg-z-bg-container p-4">
        <h3 class="m-0 text-z-sm font-heavy text-z-text">
          {{ t('fleetSettings.team.kickPolicyTitle') }}
        </h3>
        <ZFormItem :show-message="false" :label="t('fleetSettings.team.kickWindow')" :description="kickWindowHelp">
          <ZSegmented
            :model-value="settings.kickWindow"
            :options="kickWindowOptions"
            :disabled="disabled"
            :aria-label="t('fleetSettings.team.kickWindow')"
            class="w-full"
            @update:model-value="setKickWindow"
          />
        </ZFormItem>
        <ZFormItem
          v-if="settings.kickWindow === 'time'"
          :show-message="false"
          :label="t('fleetSettings.team.kickAfterHours')"
          :description="t('fleetSettings.team.kickAfterHoursHelp')"
        >
          <ZInputNumber
            v-model="settings.kickAfterHours"
            :min="1"
            :max="720"
            :step="1"
            :disabled="disabled"
            :unit="t('fleetSettings.units.hours')"
          />
        </ZFormItem>
        <ZFormItem :show-message="false" :label="t('fleetSettings.team.threshold')" :description="t('fleetSettings.team.thresholdHelp')">
          <ZInputNumber
            v-model="settings.threshold"
            :min="1"
            :max="100"
            :step="1"
            :disabled="disabled"
            :unit="t('fleetSettings.units.percent')"
          />
        </ZFormItem>
      </div>

      <div class="grid gap-4 @4xl:col-span-2 @4xl:grid-cols-2">
        <ZFormItem :show-message="false" :label="t('fleetSettings.team.checkInterval')" :description="t('fleetSettings.team.checkIntervalHelp')">
          <ZInputNumber
            v-model="settings.checkInterval"
            :min="30"
            :step="1"
            :disabled="disabled"
            :unit="t('fleetSettings.units.seconds')"
          />
        </ZFormItem>
        <ZFormItem :show-message="false" :label="t('fleetSettings.team.concurrency')" :description="t('fleetSettings.team.concurrencyHelp')">
          <ZInputNumber
            v-model="settings.concurrency"
            :min="1"
            :max="10"
            :step="1"
            :disabled="disabled"
            :unit="t('fleetSettings.units.accounts')"
          />
        </ZFormItem>
      </div>
    </div>
  </ZCard>
</template>
