<script setup lang="ts">
import { ZButton, ZDialog, ZTextarea } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { importValidationMessage, previewImportText } from '../utils/import'

const props = defineProps<{
  active: boolean
  busy: boolean
  error: string
  modelValue: boolean
  text: string
}>()

const emit = defineEmits<{
  'cancel': []
  'submit': []
  'update:modelValue': [value: boolean]
  'update:text': [value: string]
}>()

const { t } = useI18n({ useScope: 'global' })
const preview = computed(() => previewImportText(props.text))
const validationMessage = computed(() => preview.value.ok
  ? ''
  : importValidationMessage(preview.value.issue))
const submitLabel = computed(() => props.active
  ? t('fleetReauth.importDialog.submitQueue')
  : t('fleetReauth.importDialog.submitStart'))

const open = computed({
  get: () => props.modelValue,
  set: (value: boolean) => emit('update:modelValue', value),
})
const text = computed({
  get: () => props.text,
  set: (value: string) => emit('update:text', value),
})
</script>

<template>
  <ZDialog
    v-model="open"
    :title="t('fleetReauth.importDialog.title')"
    :description="t('fleetReauth.importDialog.description')"
    width="42rem"
    destroy-on-close
    :show-close="!busy"
    :close-on-click-modal="!busy"
    :close-on-press-escape="!busy"
  >
    <div class="grid gap-3">
      <p v-if="active" class="m-0 text-z-sm text-z-text-tertiary">
        {{ t('fleetReauth.importDialog.activeHint') }}
      </p>

      <div class="grid gap-1 rounded-z-sm bg-z-fill-tertiary p-3 font-mono text-z-xs text-z-text-secondary">
        <span>{{ t('fleetReauth.importDialog.formatEmailPassword2fa') }}</span>
        <span>{{ t('fleetReauth.importDialog.formatEmailPassword2faRt') }}</span>
        <span>{{ t('fleetReauth.importDialog.formatEmailPasswordEmailPassword2fa') }}</span>
        <span>{{ t('fleetReauth.importDialog.formatEmailPasswordEmailPassword2faRt') }}</span>
        <span>{{ t('fleetReauth.importDialog.formatOutlook') }}</span>
      </div>

      <p class="m-0 text-z-sm text-z-text-tertiary">
        {{ t('fleetReauth.importDialog.poolNote') }}
      </p>
      <p class="m-0 text-z-sm text-z-text-tertiary">
        {{ t('fleetReauth.importDialog.updateNote') }}
      </p>

      <div class="grid gap-1.5">
        <span class="text-z-sm font-emphasis text-z-text-secondary">
          {{ t('fleetReauth.importDialog.textareaLabel') }}
        </span>
        <ZTextarea
          v-model="text"
          :aria-label="t('fleetReauth.importDialog.textareaLabel')"
          :rows="8"
          resize="vertical"
          :disabled="busy"
          :placeholder="t('fleetReauth.importDialog.placeholder')"
        />
      </div>
      <p class="m-0 text-z-xs text-z-text-tertiary">
        {{ t('fleetReauth.importDialog.privacyNote') }}
      </p>

      <div
        v-if="text.trim()"
        class="grid gap-2 rounded-z-sm border border-z-border bg-z-bg-container p-3"
        role="status"
      >
        <strong class="text-z-sm font-heavy text-z-text">
          {{ t('fleetReauth.importDialog.previewTitle') }}
        </strong>
        <div class="flex flex-wrap gap-x-4 gap-y-1 text-z-xs text-z-text-secondary">
          <span>{{ t('fleetReauth.importDialog.previewLines', { count: preview.total }) }}</span>
          <span>{{ t('fleetReauth.importDialog.previewValid', { count: preview.valid }) }}</span>
          <span>{{ t('fleetReauth.importDialog.previewRt', { count: preview.rtCount }) }}</span>
        </div>
        <p v-if="preview.ok" class="m-0 text-z-xs text-z-success">
          {{ t('fleetReauth.importDialog.previewReady') }}
        </p>
        <p
          v-else-if="validationMessage && validationMessage !== error"
          class="m-0 break-words text-z-xs text-z-error"
          role="alert"
        >
          {{ validationMessage }}
        </p>
      </div>

      <p v-if="error" class="m-0 break-words text-z-sm text-z-error" role="alert">
        {{ error }}
      </p>
    </div>

    <template #footer>
      <ZButton :disabled="busy" @click="emit('cancel')">
        {{ t('fleetReauth.importDialog.cancel') }}
      </ZButton>
      <ZButton
        type="primary"
        :loading="busy"
        :disabled="busy || !text.trim()"
        @click="emit('submit')"
      >
        {{ submitLabel }}
        <span v-if="preview.total > 0">
          {{ t('fleetReauth.importDialog.lineCount', { count: preview.total }) }}
        </span>
      </ZButton>
    </template>
  </ZDialog>
</template>
