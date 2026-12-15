<script setup lang="ts">
import { ZButton, ZIconButton } from '@codex-proxy/ui'
import { KeyRound, Square } from '@lucide/vue'
import { useI18n } from 'vue-i18n'

defineProps<{
  accountName: string
  activeJob: boolean
  busy: boolean
  canForce: boolean
  canFreeFallback: boolean
  directoryActionsReady: boolean
  ready: boolean
}>()

const emit = defineEmits<{
  cancel: []
  force: []
  freeFallback: []
  reauthorize: []
}>()

const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <div class="flex items-center justify-center">
    <ZButton
      v-if="canForce"
      size="small"
      type="danger"
      :disabled="busy || !directoryActionsReady"
      @click="emit('force')"
    >
      {{ t('fleetReauth.rowActions.forceWrite') }}
    </ZButton>
    <ZButton
      v-else-if="canFreeFallback"
      size="small"
      type="warning"
      :disabled="busy || !directoryActionsReady"
      :title="t('fleetReauth.rowActions.freeFallbackTitle')"
      @click="emit('freeFallback')"
    >
      {{ t('fleetReauth.rowActions.freeFallback') }}
    </ZButton>
    <ZIconButton
      v-else-if="activeJob"
      size="small"
      :disabled="busy"
      :title="t('fleetReauth.rowActions.cancelTitle')"
      :aria-label="t('fleetReauth.rowActions.cancelAria', { account: accountName })"
      @click="emit('cancel')"
    >
      <Square class="size-4" />
    </ZIconButton>
    <ZIconButton
      v-else
      size="small"
      :disabled="!ready || busy || !directoryActionsReady"
      :title="t('fleetReauth.rowActions.reauthTitle')"
      :aria-label="t('fleetReauth.rowActions.reauthAria', { account: accountName })"
      @click="emit('reauthorize')"
    >
      <KeyRound class="size-4" />
    </ZIconButton>
  </div>
</template>
