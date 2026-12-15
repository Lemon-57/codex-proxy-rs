<script setup lang="ts">
import { ZConfirmDialog } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  loading: boolean
  modelValue: boolean
  selectedCount: number
  targetCount: number
}>()

const emit = defineEmits<{
  'confirm': []
  'update:modelValue': [value: boolean]
}>()

const { t } = useI18n({ useScope: 'global' })
const open = computed({
  get: () => props.modelValue,
  set: (value: boolean) => emit('update:modelValue', value),
})
const description = computed(() => props.selectedCount > props.targetCount
  ? t('fleetReauth.enableDialog.descriptionRemaining', {
      targets: props.targetCount,
      selected: props.selectedCount,
      remaining: props.selectedCount - props.targetCount,
    })
  : t('fleetReauth.enableDialog.description', { targets: props.targetCount }))
const confirmText = computed(() => t('fleetReauth.enableDialog.confirm', { count: props.targetCount }))
</script>

<template>
  <ZConfirmDialog
    v-model="open"
    :title="t('fleetReauth.enableDialog.title')"
    :confirm-text="confirmText"
    :loading="loading"
    :confirm-disabled="targetCount === 0"
    @confirm="emit('confirm')"
  >
    <p class="m-0 text-z-sm text-z-text-secondary">
      {{ description }}
    </p>
    <p class="mt-2 mb-0 text-z-sm text-z-text-tertiary">
      {{ t('fleetReauth.enableDialog.verifyNote') }}
    </p>
  </ZConfirmDialog>
</template>
