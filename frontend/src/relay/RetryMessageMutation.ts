import {commitMutation, graphql} from 'react-relay';

import type {
  RetryMessageMutation,
  RetryMessageMutation$data,
} from '../__generated__/RetryMessageMutation.graphql';
import {environment} from './environment';

const mutation = graphql`
  mutation RetryMessageMutation($messageId: String!) {
    retryMessage(messageId: $messageId) {
      taskId
      conversationId
    }
  }
`;

/** Answer a reply's message again in a new conversation forked before it. */
export function commitRetryMessage(
  messageId: string,
): Promise<RetryMessageMutation$data['retryMessage']> {
  return new Promise((resolve, reject) => {
    commitMutation<RetryMessageMutation>(environment, {
      mutation,
      variables: {messageId},
      onCompleted: (response, errors) => {
        if (errors && errors.length > 0) {
          reject(new Error(errors[0].message));
          return;
        }
        resolve(response.retryMessage);
      },
      onError: reject,
    });
  });
}
