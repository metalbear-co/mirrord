#include <signal.h>
#include <stddef.h>
#include <stdio.h>

/// Prints whether this program started with `SIGPIPE` ignored, which its parent decides, because
/// `execve` keeps an ignored signal ignored.
int main(void) {
  struct sigaction action;
  if (sigaction(SIGPIPE, NULL, &action) != 0) {
    perror("sigaction");
    return 1;
  }

  printf("SIGPIPE %s\n", action.sa_handler == SIG_IGN ? "ignored" : "default");
  return 0;
}
