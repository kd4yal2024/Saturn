/* No device access. Exercise the production speaker decisions. */
#include "../InSpkrAudio.c"
#include <assert.h>

static void TestRefill(void)
{
    bool Prefill = false, Immediate = true;
    assert(GetSpeakerWriteFrames(0, &Prefill, 0, 10000, &Immediate) == 0);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 0, &Immediate) == 1);
    assert(!Immediate);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 686, &Immediate) == 0);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 750, &Immediate) == 1);
    assert(GetSpeakerWriteFrames(127, &Prefill, 1, 500, &Immediate) == 0);
    assert(!Immediate);
    assert(GetSpeakerWriteFrames(128, &Prefill, 1, 500, &Immediate) == 0);
    assert(Immediate);
    assert(GetSpeakerWriteFrames(0, &Prefill, 1, 686, &Immediate) == 1);
    assert(GetSpeakerWriteFrames(0, &Prefill, 2, 0, &Immediate) == 2);
    assert(GetSpeakerWriteFrames(0, &Prefill, 32, 0, &Immediate) == VSPKMAXDMAWRITEFRAMES);
    assert(Prefill);
    /* A partial frame still represents data in hardware. */
    for(unsigned int Words = 1; Words < VSPKEMERGENCYLOWFRAMES * VMEMWORDSPERFRAME; ++Words)
    {
        assert(GetSpeakerWriteFrames(Words, &Prefill, 1, 749, &Immediate) == 0);
        assert(GetSpeakerWriteFrames(Words, &Prefill, 1, 750, &Immediate) == 1);
        assert(GetSpeakerWriteFrames(Words, &Prefill, 2, 0, &Immediate) == 2);
    }
    assert(GetSpeakerWriteFrames(160, &Prefill, 1, 2999, &Immediate) == 0);
    assert(GetSpeakerWriteFrames(160, &Prefill, 1, 3000, &Immediate) == 1);
    assert(GetSpeakerWriteFrames(512, &Prefill, 3, 0, &Immediate) == 3);
    assert(!Prefill);
    assert(GetSpeakerWriteFrames(512, &Prefill, 2, 2999, &Immediate) == 0);
    assert(GetSpeakerGapSilenceFrames(0, 0) == 0);
    assert(GetSpeakerGapSilenceFrames(0, 12) == VSPKGAPSILENCEMAXWRITEFRAMES);
    puts("speaker empty FIFO, 686 us incident, reserve, age and size limits passed");
}

static void TestDeadlines(void)
{
    uint64_t Now = 1000000000ULL;
    assert(SpeakerReceiveDeadlineNs(Now, 0, 0, 0, 200) == Now + 1000000);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now, 8, 0) == Now + 500000);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now - 2950000, 8, 0) == Now + 50000);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now - 3000000, 8, 0) == Now);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now, 3, 0) == Now + 250000);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now - 686000, 0, 0) == Now + 64000);
    assert(SpeakerReceiveDeadlineNs(Now, 2, Now, 0, 0) == Now);
    assert(SpeakerReceiveDeadlineNs(Now, 1, Now, 8, 1) == Now + 250000);
}

static void TestBatch(void)
{
    int Pair[2];
    struct mmsghdr Messages[3] = {0};
    struct iovec Vectors[3];
    char Bytes[3] = {0};
    for(unsigned int I = 0; I < 3; ++I)
    {
        Vectors[I] = (struct iovec){.iov_base = &Bytes[I], .iov_len = 1};
        Messages[I].msg_hdr.msg_iov = &Vectors[I];
        Messages[I].msg_hdr.msg_iovlen = 1;
    }
    assert(socketpair(AF_UNIX, SOCK_DGRAM, 0, Pair) == 0);
    uint64_t Start = GetMonotonicTimeNs();
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 3, Start + 500000) == 0);
    assert(send(Pair[1], "a", 1, 0) == 1);
    assert(send(Pair[1], "b", 1, 0) == 1);
    assert(send(Pair[1], "c", 1, 0) == 1);
    /* Expired budget must leave pending data untouched. */
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 3, Start) == 0);
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 2, GetMonotonicTimeNs() + 100000000) == 2);
    assert(Bytes[0] == 'a' && Bytes[1] == 'b');
    /* A short batch on a blocking descriptor must not wait for more. */
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 3, GetMonotonicTimeNs() + 100000000) == 1);
    assert(Bytes[0] == 'c');
    close(Pair[0]);
    assert(ReceiveActiveSpeakerBatch(Pair[0], Messages, 3, GetMonotonicTimeNs() + 100000000) == -1);
    assert(errno == EBADF);
    close(Pair[1]);
    puts("speaker receive deadlines, empty socket, expired wait, batch cap and short batch passed");
}

int main(void)
{
    TestRefill();
    TestDeadlines();
    TestBatch();
    return 0;
}
