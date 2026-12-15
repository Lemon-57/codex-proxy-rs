<script setup lang="ts">
import type { FleetReauthAccount, FleetReauthJob } from '@/api'
import { ZButton, ZCheckbox, ZDialog, ZSelect } from '@codex-proxy/ui'
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  busy: boolean
  modelValue: boolean
  source?: FleetReauthJob
  target?: FleetReauthAccount
}>()

const emit = defineEmits<{
  'redetect': []
  'submit': [workspaceId: string]
  'update:modelValue': [value: boolean]
}>()

const { t } = useI18n({ useScope: 'global' })
const workspaceId = ref('')
const confirmed = ref(false)
const open = computed({
  get: () => props.modelValue,
  set: (value: boolean) => emit('update:modelValue', value),
})
const workspaceOptions = computed(() => (props.source?.workspaceChoices ?? []).map(choice => ({
  value: choice.id,
  label: choice.id,
})))
const workspaceChoices = computed(() => props.source?.workspaceChoices ?? [])
const targetName = computed(() => props.target?.email || props.target?.name || '')

watch(() => props.modelValue, (value) => {
  if (value) {
    workspaceId.value = ''
    confirmed.value = false
  }
})
watch(() => props.source?.requestId, () => {
  workspaceId.value = ''
  confirmed.value = false
})
</script>

<template>
  <ZDialog
    v-model="open"
    :title="t('fleetReauth.forceDialog.title')"
    width="34rem"
    :show-close="!busy"
    :close-on-click-modal="!busy"
    :close-on-press-escape="!busy"
  >
    <div class="grid gap-3">
      <p class="m-0 font-emphasis text-z-text">
        {{ targetName }}
      </p>

      <template v-if="workspaceChoices.length">
        <p class="m-0 text-z-sm text-z-text-secondary">
          {{ t('fleetReauth.forceDialog.choose') }}
        </p>
        <ZSelect
          v-model="workspaceId"
          :options="workspaceOptions"
          :aria-label="t('fleetReauth.forceDialog.workspaceAria')"
        />
        <p class="m-0 text-z-sm text-z-error">
          {{ t('fleetReauth.forceDialog.warning') }}
        </p>
        <p class="m-0 text-z-sm text-z-text-tertiary">
          {{ t('fleetReauth.forceDialog.info') }}
        </p>
        <ZCheckbox
          v-model="confirmed"
          :disabled="busy"
          :label="t('fleetReauth.forceDialog.confirm')"
        />
      </template>
      <p v-else class="m-0 text-z-sm text-z-text-tertiary">
        {{ t('fleetReauth.forceDialog.noWorkspaces') }}
      </p>
    </div>

    <template #footer>
      <ZButton :disabled="busy" @click="open = false">
        {{ t('fleetReauth.forceDialog.cancel') }}
      </ZButton>
      <ZButton
        v-if="!workspaceChoices.length"
        :disabled="busy || !target"
        @click="emit('redetect')"
      >
        {{ t('fleetReauth.forceDialog.redetect') }}
      </ZButton>
      <ZButton
        v-else
        type="danger"
        :loading="busy"
        :disabled="busy || !confirmed || !workspaceId"
        @click="emit('submit', workspaceId)"
      >
        {{ t('fleetReauth.forceDialog.confirmSubmit') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
