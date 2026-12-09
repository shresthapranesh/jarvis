import {createFileRoute, redirect} from '@tanstack/react-router';

// Folded into another section when Settings was regrouped; kept so old links land.
export const Route = createFileRoute('/settings/notifications')({
  beforeLoad: () => {
    throw redirect({to: '/settings/bots', replace: true});
  },
});
