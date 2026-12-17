#pragma once

#include <gst/gst.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>

static volatile sig_atomic_t stopped;

static void stop(int signal_number)
{
    (void)signal_number;
    stopped = 1;
}

static void install_signal_handlers(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = stop;
    sigemptyset(&action.sa_mask);
    sigaction(SIGTERM, &action, NULL);
    sigaction(SIGINT, &action, NULL);
    signal(SIGPIPE, SIG_IGN);
}

static bool fail(const char *message)
{
    fprintf(stderr, "%s\n", message);
    return false;
}

static bool check_pipeline(GstBus *bus, GstClockTime timeout, const char *end_message)
{
    g_autoptr(GstMessage) message = gst_bus_timed_pop_filtered(
        bus, timeout, (GstMessageType)(GST_MESSAGE_ERROR | GST_MESSAGE_EOS));
    if (!message)
        return true;
    if (GST_MESSAGE_TYPE(message) == GST_MESSAGE_EOS)
        return fail(end_message);
    g_autoptr(GError) failure = NULL;
    g_autofree gchar *detail = NULL;
    gst_message_parse_error(message, &failure, &detail);
    fprintf(stderr, "%s: %s\n", GST_OBJECT_NAME(message->src), failure->message);
    return detail ? fail(detail) : false;
}
