#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <unistd.h>

#ifdef __linux__
#include <sys/eventfd.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#endif

/// Writes a remote source file twice the size of a pipe, then `sendfile`s it into a non-blocking pipe
/// that has room for less than what is asked:
///
/// 1. With an offset, into a pipe with one free page. Checks that one page is sent, `*offset`
///    moves by one page, and the file position stays put.
/// 2. Without an offset, into a full pipe. Checks for -1 with `EAGAIN` and that the file position
///    stays put.
/// 3. Without an offset, into a pipe with one free page. Checks that one page is sent and the file
///    position moves by one page.
/// 4. The whole file, with and without an offset, reading the pipe empty after every call. Checks
///    that what comes out of the pipe matches the file byte for byte.
///
/// The pipe is filled one page at a time, so freeing one page leaves exactly one page of room.
/// Only Linux accepts a pipe as the `sendfile` output, so elsewhere the app does nothing.
static const char *SOURCE_PATH = "/sendfile_partial_source";
static const char *DESTINATION_PATH = "/sendfile_partial_destination";

#ifdef __linux__

static size_t page;
static size_t source_size;
static unsigned char *source_data;

static size_t fill_pipe(int pipe_write, unsigned char *chunk)
{
  size_t pages = 0;
  ssize_t written;
  while ((written = write(pipe_write, chunk, page)) > 0)
  {
    assert(written == (ssize_t)page);
    pages++;
  }
  assert(errno == EAGAIN);
  return pages;
}

static void drain_pipe(int pipe_read, unsigned char *chunk)
{
  while (read(pipe_read, chunk, page) > 0)
  {
  }
  assert(errno == EAGAIN);
}

/// Leaves one free pipe slot and returns the number of filler pages still in the pipe.
static size_t fill_pipe_but_one_page(int pipe_read, int pipe_write, unsigned char *chunk)
{
  drain_pipe(pipe_read, chunk);
  size_t pages = fill_pipe(pipe_write, chunk);
  ssize_t read_size = read(pipe_read, chunk, page);
  assert(read_size == (ssize_t)page);
  return pages - 1;
}

static void partial_write_with_offset(int source, int pipe_read, int pipe_write, unsigned char *chunk)
{
  fill_pipe_but_one_page(pipe_read, pipe_write, chunk);
  off_t rewound = lseek(source, 0, SEEK_SET);
  assert(rewound == 0);

  off_t offset = 0;
  ssize_t result = sendfile(pipe_write, source, &offset, source_size);
  off_t position = lseek(source, 0, SEEK_CUR);
  if (result != (ssize_t)page || offset != (off_t)page || position != 0)
  {
    fprintf(stderr, "partial write with offset: sendfile returned %zd, offset %lld, position %lld\n",
            result, (long long)offset, (long long)position);
  }
  assert(result == (ssize_t)page);
  assert(offset == (off_t)page);
  assert(position == 0);
}

static void eagain_without_offset(int source, int pipe_read, int pipe_write, unsigned char *chunk)
{
  drain_pipe(pipe_read, chunk);
  fill_pipe(pipe_write, chunk);
  off_t rewound = lseek(source, 0, SEEK_SET);
  assert(rewound == 0);

  ssize_t result = sendfile(pipe_write, source, NULL, page);
  int sendfile_errno = errno;
  off_t position = lseek(source, 0, SEEK_CUR);
  if (result != -1 || sendfile_errno != EAGAIN || position != 0)
  {
    fprintf(stderr, "EAGAIN without offset: sendfile returned %zd, errno %d, position %lld\n",
            result, sendfile_errno, (long long)position);
  }
  assert(result == -1);
  assert(sendfile_errno == EAGAIN);
  assert(position == 0);
}

static void partial_write_without_offset(int source, int pipe_read, int pipe_write, unsigned char *chunk)
{
  fill_pipe_but_one_page(pipe_read, pipe_write, chunk);
  off_t rewound = lseek(source, 0, SEEK_SET);
  assert(rewound == 0);

  ssize_t result = sendfile(pipe_write, source, NULL, source_size);
  off_t position = lseek(source, 0, SEEK_CUR);
  if (result != (ssize_t)page || position != (off_t)page)
  {
    fprintf(stderr, "partial write without offset: sendfile returned %zd, position %lld\n",
            result, (long long)position);
  }
  assert(result == (ssize_t)page);
  assert(position == (off_t)page);
}

/// Sends the whole source through the pipe, always asking for everything that is left, which is
/// more than the pipe can hold. Whatever goes through must match the source byte for byte.
static void copy_whole_file(int source, int pipe_read, int pipe_write, unsigned char *chunk, int use_offset)
{
  drain_pipe(pipe_read, chunk);
  off_t rewound = lseek(source, 0, SEEK_SET);
  assert(rewound == 0);

  unsigned char *received = malloc(source_size);
  assert(received != NULL);
  size_t sent = 0;
  size_t received_size = 0;
  off_t offset = 0;

  while (sent < source_size)
  {
    ssize_t result = sendfile(pipe_write, source, use_offset ? &offset : NULL, source_size - sent);
    if (result == 0)
    {
      break;
    }
    if (result < 0)
    {
      assert(errno == EAGAIN);
    }
    else
    {
      sent += result;
    }

    ssize_t bytes;
    while ((bytes = read(pipe_read, received + received_size, source_size - received_size)) > 0)
    {
      received_size += bytes;
    }
  }

  if (sent != source_size || received_size != source_size || memcmp(received, source_data, source_size) != 0)
  {
    fprintf(stderr, "copy %s offset: sent %zu, received %zu, expected %zu, contents %s\n",
            use_offset ? "with" : "without", sent, received_size, source_size,
            received_size == source_size && memcmp(received, source_data, source_size) == 0 ? "match" : "differ");
  }
  assert(sent == source_size);
  assert(received_size == source_size);
  int comparison = memcmp(received, source_data, source_size);
  assert(comparison == 0);

  free(received);
}

static void partial_socket_to_pipe(int pipe_read, int pipe_write, unsigned char *chunk)
{
  // Linux versions without socket-to-pipe sendfile support return EINVAL without consuming input.
  // Use the system call directly to determine what libc should do on this kernel.
  int reference[2];
  int socketpair_result = socketpair(AF_UNIX, SOCK_STREAM, 0, reference);
  assert(socketpair_result == 0);
  ssize_t written = write(reference[0], source_data, 2 * page);
  assert(written == (ssize_t)(2 * page));
  fill_pipe_but_one_page(pipe_read, pipe_write, chunk);
  ssize_t reference_result = syscall(SYS_sendfile, pipe_write, reference[1], NULL, 2 * page);
  int supported = reference_result >= 0;
  assert(supported || (reference_result == -1 && errno == EINVAL));
  close(reference[0]);
  close(reference[1]);

  int sockets[2];
  socketpair_result = socketpair(AF_UNIX, SOCK_STREAM, 0, sockets);
  assert(socketpair_result == 0);
  // The first socket fragment can fill the free pipe slot with less than a page.
  size_t first_chunk = page / 2;
  size_t second_chunk = 2 * page - first_chunk;
  written = write(sockets[0], source_data, first_chunk);
  assert(written == (ssize_t)first_chunk);
  written = write(sockets[0], source_data + first_chunk, second_chunk);
  assert(written == (ssize_t)second_chunk);
  close(sockets[0]);
  size_t filler_pages = fill_pipe_but_one_page(pipe_read, pipe_write, chunk);

  ssize_t result = sendfile(pipe_write, sockets[1], NULL, 2 * page);
  if (supported)
  {
    assert(result > 0 && result < (ssize_t)(2 * page));
  }
  else
  {
    assert(result == -1 && errno == EINVAL);
  }

  unsigned char *received = malloc(2 * page);
  assert(received != NULL);
  for (size_t i = 0; i < filler_pages; i++)
  {
    ssize_t read_size = read(pipe_read, chunk, page);
    assert(read_size == (ssize_t)page);
  }
  size_t sent = result > 0 ? (size_t)result : 0;
  if (sent > 0)
  {
    ssize_t read_size = read(pipe_read, received, sent);
    assert(read_size == (ssize_t)sent);
  }
  ssize_t read_size = read(pipe_read, chunk, 1);
  assert(read_size == -1 && errno == EAGAIN);
  size_t remaining = 2 * page - sent;
  ssize_t received_size = recv(sockets[1], received + sent, remaining, MSG_WAITALL);
  assert(received_size == (ssize_t)remaining);
  received_size = recv(sockets[1], chunk, 1, MSG_DONTWAIT);
  assert(received_size == 0);
  int comparison = memcmp(received, source_data, 2 * page);
  assert(comparison == 0);

  free(received);
  close(sockets[1]);
}

static void unseekable_input_to_remote_file(unsigned char *chunk)
{
  int destination = open(DESTINATION_PATH, O_WRONLY);
  assert(destination >= 0);

  int sockets[2];
  int socketpair_result = socketpair(AF_UNIX, SOCK_STREAM, 0, sockets);
  assert(socketpair_result == 0);
  ssize_t written = write(sockets[0], source_data, page);
  assert(written == (ssize_t)page);
  close(sockets[0]);

  ssize_t sent = sendfile(destination, sockets[1], NULL, 0);
  if (getenv("EXPECT_ZERO_LENGTH_SENDFILE_EINVAL") != NULL)
  {
    assert(sent == -1 && errno == EINVAL);
  }
  else
  {
    assert(sent == 0);
  }
  sent = sendfile(destination, sockets[1], NULL, page);
  assert(sent == -1);
  ssize_t read_size = read(sockets[1], chunk, page);
  assert(read_size == (ssize_t)page);
  int comparison = memcmp(chunk, source_data, page);
  assert(comparison == 0);

  close(sockets[1]);

  // eventfd can accept lseek without having a file position. Reading it clears its counter.
  int event = eventfd(1, EFD_NONBLOCK);
  assert(event >= 0);
  sent = sendfile(destination, event, NULL, sizeof(eventfd_t));
  assert(sent == -1);
  eventfd_t counter = 0;
  int read_result = eventfd_read(event, &counter);
  assert(read_result == 0);
  assert(counter == 1);
  close(event);

  close(destination);
}

int main()
{
  page = (size_t)sysconf(_SC_PAGESIZE);

  int pipes[2];
  int result = pipe2(pipes, O_NONBLOCK);
  assert(result == 0);
  int pipe_read = pipes[0];
  int pipe_write = pipes[1];

  // Bigger than the pipe, so a single `sendfile` of the whole source can never fit.
  int pipe_size = fcntl(pipe_write, F_GETPIPE_SZ);
  assert(pipe_size > 0);
  source_size = (size_t)pipe_size * 2;

  // A pattern that doesn't repeat on page boundaries, so skipped bytes show up as a mismatch.
  source_data = malloc(source_size);
  assert(source_data != NULL);
  for (size_t i = 0; i < source_size; i++)
  {
    source_data[i] = (unsigned char)(i % 251);
  }

  int source = open(SOURCE_PATH, O_CREAT | O_RDWR | O_TRUNC, 0600);
  assert(source >= 0);
  ssize_t written = write(source, source_data, source_size);
  assert(written == (ssize_t)source_size);

  unsigned char *chunk = malloc(page);
  assert(chunk != NULL);
  memset(chunk, 'x', page);

  partial_write_with_offset(source, pipe_read, pipe_write, chunk);
  eagain_without_offset(source, pipe_read, pipe_write, chunk);
  partial_write_without_offset(source, pipe_read, pipe_write, chunk);
  copy_whole_file(source, pipe_read, pipe_write, chunk, 1);
  copy_whole_file(source, pipe_read, pipe_write, chunk, 0);
  close(source);
  unseekable_input_to_remote_file(chunk);
  partial_socket_to_pipe(pipe_read, pipe_write, chunk);

  free(chunk);
  free(source_data);
  return 0;
}

#else

int main()
{
  (void)SOURCE_PATH;
  (void)DESTINATION_PATH;
  return 0;
}

#endif
