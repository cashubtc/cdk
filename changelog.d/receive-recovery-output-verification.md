Fixed

- cdk: Require verified restored outputs before completing receive saga recovery, marking externally spent receives as failed instead of completed and checking restored proof states without overwriting existing local reservations.
