<script setup lang="ts">
import type { FleetReauthAuthorizationRowView } from '../utils/format'
import { ZPopover } from '@codex-proxy/ui'
import { CircleCheck, RefreshCw } from '@lucide/vue'
import { useMediaQuery } from '@vueuse/core'
import { computed } from 'vue'
import { displayTime } from '../utils/format'

const props = defineProps<{
  active: boolean
  view: FleetReauthAuthorizationRowView
}>()

const canHover = useMediaQuery('(hover: hover)')
const toneClass = computed(() => props.view.tone === 'danger'
  ? 'text-z-error'
  : props.view.tone === 'success'
    ? 'text-z-success'
    : 'text-z-text')
// 行内只补充历史结果或失败原因，来源、说明和时间放进浮层
const inline = computed(() => {
  if (props.view.history)
    return props.view.history
  if (props.view.tone === 'danger')
    return props.view.detail
  return ''
})
const hasDetails = computed(() => !!(props.view.history || props.view.source || props.view.detail || props.view.time != null))
</script>

<template>
  <ZPopover
    class="w-full min-w-0"
    :disabled="!hasDetails"
    :trigger="canHover ? ['hover', 'click'] : 'click'"
    placement="top-start"
    :show-after="240"
  >
    <template #reference="{ open }">
      <component
        :is="hasDetails ? 'button' : 'span'"
        :type="hasDetails ? 'button' : undefined"
        class="flex w-full min-w-0 items-center gap-1.5 rounded-z-sm bg-transparent p-0 text-left outline-none focus-visible:ring-2 focus-visible:ring-z-control-outline"
        :aria-expanded="hasDetails ? open : undefined"
        :aria-haspopup="hasDetails ? 'dialog' : undefined"
      >
        <RefreshCw
          v-if="active"
          class="size-3.5 shrink-0 animate-spin motion-reduce:animate-none"
          :class="toneClass"
          aria-hidden="true"
        />
        <CircleCheck
          v-else-if="view.tone === 'success'"
          class="size-3.5 shrink-0"
          :class="toneClass"
          aria-hidden="true"
        />
        <span class="min-w-0 truncate font-emphasis" :class="toneClass">{{ view.label }}</span>
        <span v-if="inline" class="min-w-0 flex-1 truncate text-z-xs text-z-text-tertiary">{{ inline }}</span>
      </component>
    </template>
    <section
      role="dialog"
      :aria-label="view.label"
      class="grid max-w-80 gap-1 p-3 text-z-xs leading-relaxed text-z-text-secondary"
    >
      <strong class="text-z-sm font-emphasis" :class="toneClass">{{ view.label }}</strong>
      <p v-if="view.history" class="m-0">
        {{ view.history }}
      </p>
      <p v-if="view.source" class="m-0">
        {{ view.source }}
      </p>
      <p v-if="view.detail" class="m-0 break-words">
        {{ view.detail }}
      </p>
      <p v-if="view.time != null" class="m-0 text-z-text-tertiary">
        {{ view.timeLabel }}{{ displayTime(view.time) }}
      </p>
    </section>
  </ZPopover>
</template>
