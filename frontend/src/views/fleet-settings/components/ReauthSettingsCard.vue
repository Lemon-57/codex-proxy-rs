<script setup lang="ts">
import type { ReauthSettingsForm } from '../types'
import type { FleetSettingsReauthConfig, FleetSettingsStatus } from '@/api'
import {
  ZButton,
  ZCard,
  ZFormItem,
  ZInput,
  ZInputNumber,
  ZSwitch,
  ZTag,
  ZTextarea,
} from '@codex-proxy/ui'
import { Save } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  saving: boolean
  dirty: boolean
  disabled: boolean
  error: string
  statusError: string
  activation: boolean
  activationAvailable: boolean
  activationSaving: boolean
  activationError: string
  config: FleetSettingsReauthConfig | null
  status: FleetSettingsStatus | null
}>()

const emit = defineEmits<{
  save: []
  toggleActivation: [enabled: boolean]
}>()

const { t } = useI18n({ useScope: 'global' })
const form = defineModel<ReauthSettingsForm>('form', { required: true })

const secretPlaceholders = computed(() => ({
  poolToken: props.config?.poolTokenSet
    ? t('fleetSettings.reauth.secretSetKeep')
    : t('fleetSettings.reauth.secretNotSet'),
  mailshopRtApiKey: props.config?.mailshopRtApiKeySet
    ? t('fleetSettings.reauth.secretSetKeep')
    : t('fleetSettings.reauth.secretNotSet'),
  mailcomKey: props.config?.mailcomKeySet
    ? t('fleetSettings.reauth.secretSetKeep')
    : t('fleetSettings.reauth.secretNotSet'),
}))

function secretLabel(configured: boolean) {
  return configured
    ? t('fleetSettings.reauth.secretConfigured')
    : t('fleetSettings.reauth.secretMissing')
}
</script>

<template>
  <ZCard
    :title="t('fleetSettings.reauth.title')"
    :description="t('fleetSettings.reauth.description')"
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

    <div class="mb-5 flex flex-wrap items-center gap-2 rounded-z border border-z-border bg-z-bg-container px-3 py-2.5">
      <span class="text-z-sm font-heavy text-z-text">{{ t('fleetSettings.reauth.statusTitle') }}</span>
      <ZTag
        :type="props.status?.ready ? 'success' : 'danger'"
        size="small"
      >
        {{ props.status?.ready
          ? t('fleetSettings.reauth.moduleReady')
          : t('fleetSettings.reauth.moduleNotReady') }}
      </ZTag>
      <ZTag
        :type="props.status?.runtimeReady ? 'success' : 'warning'"
        size="small"
      >
        {{ props.status?.runtimeReady
          ? t('fleetSettings.reauth.runtimeReady')
          : t('fleetSettings.reauth.runtimeNotReady') }}
      </ZTag>
      <span v-if="statusError" class="w-full text-z-xs text-z-error">{{ statusError }}</span>
    </div>

    <div class="mb-5 flex flex-wrap items-center justify-between gap-3 rounded-z border border-z-border bg-z-bg-container p-4">
      <div class="min-w-0">
        <strong class="block text-z font-heavy text-z-text">
          {{ t('fleetSettings.reauth.backgroundAutomation') }}
        </strong>
        <span class="mt-1 block text-z-sm text-z-text-tertiary">
          {{ t('fleetSettings.reauth.backgroundAutomationHelp') }}
        </span>
      </div>
      <ZSwitch
        :model-value="activation"
        :disabled="disabled || activationSaving || !activationAvailable"
        :aria-label="t('fleetSettings.reauth.backgroundAutomation')"
        @update:model-value="emit('toggleActivation', $event)"
      />
    </div>

    <div class="grid gap-4 @4xl:grid-cols-2">
      <ZFormItem
        class="@4xl:col-span-2"
        :show-message="false"
        :label="t('fleetSettings.reauth.poolUrl')"
        :description="t('fleetSettings.reauth.poolUrlHelp')"
      >
        <ZInput
          v-model="form.poolUrl"
          :disabled="disabled"
          :placeholder="t('fleetSettings.reauth.poolUrlPlaceholder')"
        />
      </ZFormItem>

      <ZFormItem :show-message="false" :label="t('fleetSettings.reauth.poolToken')">
        <template #label-extra>
          <ZTag :type="config?.poolTokenSet ? 'success' : 'default'" size="small">
            {{ secretLabel(Boolean(config?.poolTokenSet)) }}
          </ZTag>
        </template>
        <ZInput
          v-model="form.poolToken"
          type="password"
          show-password
          autocomplete="new-password"
          :disabled="disabled"
          :placeholder="secretPlaceholders.poolToken"
        />
      </ZFormItem>

      <ZFormItem :show-message="false" :label="t('fleetSettings.reauth.concurrency')" :description="t('fleetSettings.reauth.concurrencyHelp')">
        <ZInputNumber
          v-model="form.concurrency"
          :min="1"
          :max="16"
          :step="1"
          :disabled="disabled"
          :unit="t('fleetSettings.units.accounts')"
        />
      </ZFormItem>

      <ZFormItem :show-message="false" :label="t('fleetSettings.reauth.mailcomKey')" :description="t('fleetSettings.reauth.mailcomKeyHelp')">
        <template #label-extra>
          <ZTag :type="config?.mailcomKeySet ? 'success' : 'default'" size="small">
            {{ secretLabel(Boolean(config?.mailcomKeySet)) }}
          </ZTag>
        </template>
        <ZInput
          v-model="form.mailcomKey"
          type="password"
          show-password
          autocomplete="new-password"
          :disabled="disabled"
          :placeholder="secretPlaceholders.mailcomKey"
        />
      </ZFormItem>

      <ZFormItem :show-message="false" :label="t('fleetSettings.reauth.mailshopKey')" :description="t('fleetSettings.reauth.mailshopKeyHelp')">
        <template #label-extra>
          <ZTag :type="config?.mailshopRtApiKeySet ? 'success' : 'default'" size="small">
            {{ secretLabel(Boolean(config?.mailshopRtApiKeySet)) }}
          </ZTag>
        </template>
        <ZInput
          v-model="form.mailshopRtApiKey"
          type="password"
          show-password
          autocomplete="new-password"
          :disabled="disabled"
          :placeholder="secretPlaceholders.mailshopRtApiKey"
        />
      </ZFormItem>

      <ZFormItem
        class="@4xl:col-span-2"
        :show-message="false"
        :label="t('fleetSettings.reauth.mailshopEmails')"
        :description="t('fleetSettings.reauth.mailshopEmailsHelp')"
      >
        <ZTextarea
          v-model="form.mailshopRtEmailsText"
          :rows="4"
          :autosize="{ minRows: 4, maxRows: 10 }"
          resize="vertical"
          :disabled="disabled"
          :placeholder="t('fleetSettings.reauth.mailshopEmailsPlaceholder')"
        />
      </ZFormItem>
    </div>

    <p class="mt-4 mb-0 text-z-xs leading-relaxed text-z-text-tertiary">
      {{ t('fleetSettings.reauth.secretNote') }}
    </p>
  </ZCard>
</template>
