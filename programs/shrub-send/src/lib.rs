use anchor_lang::prelude::*;
use anchor_spl::token::{self, Mint, Token, TokenAccount, Transfer};
use anchor_spl::associated_token::AssociatedToken;

declare_id!("7X6psDPSevanaaCxVPbGMGS4ZmKEH36f7ok6kf4NfSaA");

const PLATFORM_FEE_BPS: u64 = 100; // 0.1% = 100 basis points (sender pays all)
const MAX_REGISTRY_SLOTS: usize = 13; // Reduced from 20 to 13 to fit stack limits
const MAX_ATTEMPTS: u8 = 3; // 0, 1, 2 attempts allowed (fail on 3rd)
const MIN_TRANSFER_AMOUNT: u64 = 1000; // Minimum 0.001 USDC (in micro units)
const MAX_TRANSFER_AMOUNT: u64 = 1_000_000_000_000; // Maximum 1M USDC (in micro units)

// Platform fee collection ATA (USDC token account)
const FEE_COLLECTOR_ATA: Pubkey = pubkey!("8JQiFxvoPEVoSwbTL1EKq9PQmMv1mffqriJ2WpMb7c1d");

#[program]
pub mod shrub_send {
    use super::*;

    pub fn initialize_sender_registry(ctx: Context<InitializeSenderRegistry>) -> Result<()> {
        let registry = &mut ctx.accounts.sender_registry;
        registry.slots = core::array::from_fn(|_| SenderSlot::default());
        msg!("Sender registry initialized for user: {}", ctx.accounts.user.key());
        Ok(())
    }

    pub fn initialize_receiver_registry(ctx: Context<InitializeReceiverRegistry>) -> Result<()> {
        let registry = &mut ctx.accounts.receiver_registry;
        registry.slots = core::array::from_fn(|_| ReceiverSlot::default());
        msg!("Receiver registry initialized for user: {}", ctx.accounts.user.key());
        Ok(())
    }

    pub fn send_transfer(
        ctx: Context<SendTransfer>,
        amount: u64,
        code_hash: [u8; 32],
    ) -> Result<()> {
        // Input validation
        require!(amount >= MIN_TRANSFER_AMOUNT, ShrubSendError::AmountTooSmall);
        require!(amount <= MAX_TRANSFER_AMOUNT, ShrubSendError::AmountTooLarge);
        require!(code_hash != [0; 32], ShrubSendError::InvalidCodeHash);

        // Calculate platform fee (sender pays all 0.1%)
        let platform_fee = amount.checked_mul(PLATFORM_FEE_BPS)
            .ok_or(ShrubSendError::Overflow)?
            .checked_div(10000)
            .ok_or(ShrubSendError::Overflow)?;
        let adjusted_amount = amount.checked_sub(platform_fee)
            .ok_or(ShrubSendError::InsufficientAmount)?;

        // Transfer platform fee to collector
        if platform_fee > 0 {
            token::transfer(
                CpiContext::new(
                    ctx.accounts.token_program.to_account_info(),
                    Transfer {
                        from: ctx.accounts.sender_token_account.to_account_info(),
                        to: ctx.accounts.fee_collector_token_account.to_account_info(),
                        authority: ctx.accounts.sender.to_account_info(),
                    },
                ),
                platform_fee,
            )?;
        }

        // Transfer adjusted amount to escrow
        token::transfer(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.sender_token_account.to_account_info(),
                    to: ctx.accounts.escrow_token_account.to_account_info(),
                    authority: ctx.accounts.sender.to_account_info(),
                },
            ),
            adjusted_amount,
        )?;

        // Find empty slot in sender registry or fail if full
        let sender_registry = &mut ctx.accounts.sender_registry;
        let mut sender_slot_index: Option<usize> = None;
        for (i, slot) in sender_registry.slots.iter().enumerate() {
            if !slot.active {
                sender_slot_index = Some(i);
                break;
            }
        }

        let sender_index = sender_slot_index.ok_or(ShrubSendError::RegistryFull)?;

        // Find empty slot in receiver registry or fail if full
        let receiver_registry = &mut ctx.accounts.receiver_registry;
        let mut receiver_slot_index: Option<usize> = None;
        for (i, slot) in receiver_registry.slots.iter().enumerate() {
            if !slot.active {
                receiver_slot_index = Some(i);
                break;
            }
        }

        let receiver_index = receiver_slot_index.ok_or(ShrubSendError::RegistryFull)?;

        // Store the escrow bump for future use
        let escrow_account = &mut ctx.accounts.escrow;
        escrow_account.bump = ctx.bumps.escrow;

        // Update sender slot
        sender_registry.slots[sender_index] = SenderSlot {
            recipient: ctx.accounts.recipient.key(),
            amount: adjusted_amount,
            code_hash,
            attempts: 0,
            active: true,
            current_commit_hash: None,
        };

        // Update receiver slot
        receiver_registry.slots[receiver_index] = ReceiverSlot {
            sender: ctx.accounts.sender.key(),
            amount: adjusted_amount,
            code_hash,
            attempts: 0,
            active: true,
            current_commit_hash: None,
        };

        msg!("Transfer sent from {} to {} at sender slot {} and receiver slot {}", ctx.accounts.sender.key(), ctx.accounts.recipient.key(), sender_index, receiver_index);
        Ok(())
    }

    pub fn commit_transfer(
        ctx: Context<CommitTransfer>,
        sender_slot_index: u8,
        receiver_slot_index: u8,
        commit_hash: [u8; 32],
        escrow_bump: u8,
    ) -> Result<()> {
        let sender_registry = &mut ctx.accounts.sender_registry;
        let receiver_registry = &mut ctx.accounts.receiver_registry;

        require!((sender_slot_index as usize) < MAX_REGISTRY_SLOTS, ShrubSendError::InvalidSlotIndex);
        require!((receiver_slot_index as usize) < MAX_REGISTRY_SLOTS, ShrubSendError::InvalidSlotIndex);

        // Get slots
        let sender_slot = &mut sender_registry.slots[sender_slot_index as usize];
        let receiver_slot = &mut receiver_registry.slots[receiver_slot_index as usize];

        // Validate active and matching
        require!(sender_slot.active, ShrubSendError::SlotNotActive);
        require!(receiver_slot.active, ShrubSendError::SlotNotActive);
        require!(sender_slot.recipient == ctx.accounts.recipient.key(), ShrubSendError::UnauthorizedRecipient);
        require!(receiver_slot.sender == ctx.accounts.sender.key(), ShrubSendError::UnauthorizedSender);
        require!(sender_slot.amount == receiver_slot.amount, ShrubSendError::AmountMismatch);
        require!(sender_slot.code_hash == receiver_slot.code_hash, ShrubSendError::CodeHashMismatch);

        // Increment attempts on commit (to prevent sim brute-force on commit)
        sender_slot.attempts += 1;
        receiver_slot.attempts += 1;

        // Update commit
        sender_slot.current_commit_hash = Some(commit_hash);
        receiver_slot.current_commit_hash = Some(commit_hash);

        msg!("Commit registered for sender slot {} and receiver slot {}", sender_slot_index, receiver_slot_index);
        Ok(())
    }

    pub fn reveal_transfer(
        ctx: Context<RevealTransfer>,
        sender_slot_index: u8,
        receiver_slot_index: u8,
        original_code: String,
        nonce: u64,
        commit_hash: [u8; 32],
    ) -> Result<()> {
        let sender_registry = &mut ctx.accounts.sender_registry;
        let receiver_registry = &mut ctx.accounts.receiver_registry;

        require!((sender_slot_index as usize) < MAX_REGISTRY_SLOTS, ShrubSendError::InvalidSlotIndex);
        require!((receiver_slot_index as usize) < MAX_REGISTRY_SLOTS, ShrubSendError::InvalidSlotIndex);

        // Get slots
        let sender_slot = &mut sender_registry.slots[sender_slot_index as usize];
        let receiver_slot = &mut receiver_registry.slots[receiver_slot_index as usize];

        // Validate active and matching
        require!(sender_slot.active, ShrubSendError::SlotNotActive);
        require!(receiver_slot.active, ShrubSendError::SlotNotActive);
        require!(sender_slot.recipient == ctx.accounts.recipient.key(), ShrubSendError::UnauthorizedRecipient);
        require!(receiver_slot.sender == ctx.accounts.sender.key(), ShrubSendError::UnauthorizedSender);
        require!(sender_slot.amount == receiver_slot.amount, ShrubSendError::AmountMismatch);
        require!(sender_slot.code_hash == receiver_slot.code_hash, ShrubSendError::CodeHashMismatch);

        // Check if attempts exceeded (from previous commits)
        require!(sender_slot.attempts < MAX_ATTEMPTS, ShrubSendError::AttemptsExhausted);

        // Verify commit
        require!(sender_slot.current_commit_hash == Some(commit_hash), ShrubSendError::NoCommitFound);
        require!(receiver_slot.current_commit_hash == Some(commit_hash), ShrubSendError::NoCommitFound);
        let reveal_data = format!("{}{}", original_code, nonce);
        let computed_hash = anchor_lang::solana_program::hash::hash(reveal_data.as_bytes()).to_bytes();
        require!(computed_hash == commit_hash, ShrubSendError::InvalidReveal);

        // Verify code
        let code_hash = anchor_lang::solana_program::hash::hash(original_code.as_bytes()).to_bytes();
        require!(code_hash == sender_slot.code_hash, ShrubSendError::InvalidCode);

        // Transfer from escrow to recipient
        let amount = sender_slot.amount;
        let sender_key = ctx.accounts.sender.key();
        let recipient_key = ctx.accounts.recipient.key();
        let seeds = &[b"escrow", sender_key.as_ref(), recipient_key.as_ref(), &[ctx.accounts.escrow.bump]];
        let signer = &[&seeds[..]];
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.escrow_token_account.to_account_info(),
                    to: ctx.accounts.recipient_token_account.to_account_info(),
                    authority: ctx.accounts.escrow.to_account_info(),
                },
                signer,
            ),
            amount,
        )?;

        // Mark slots inactive
        sender_slot.active = false;
        receiver_slot.active = false;

        // Clear commit hashes
        sender_slot.current_commit_hash = None;
        receiver_slot.current_commit_hash = None;

        msg!("Transfer claimed from sender slot {} to receiver slot {}", sender_slot_index, receiver_slot_index);
        Ok(())
    }


    pub fn recall_funds(
        ctx: Context<RecallFunds>,
        sender_slot_index: u8,
        receiver_slot_index: u8,
        escrow_bump: u8,
    ) -> Result<()> {
        let sender_registry = &mut ctx.accounts.sender_registry;
        let receiver_registry = &mut ctx.accounts.receiver_registry;

        require!((sender_slot_index as usize) < MAX_REGISTRY_SLOTS, ShrubSendError::InvalidSlotIndex);
        require!((receiver_slot_index as usize) < MAX_REGISTRY_SLOTS, ShrubSendError::InvalidSlotIndex);

        // Get slots
        let sender_slot = &mut sender_registry.slots[sender_slot_index as usize];
        let receiver_slot = &mut receiver_registry.slots[receiver_slot_index as usize];

        // Validate active and matching
        require!(sender_slot.active, ShrubSendError::SlotNotActive);
        require!(receiver_slot.active, ShrubSendError::SlotNotActive);
        require!(sender_slot.recipient == ctx.accounts.recipient.key(), ShrubSendError::UnauthorizedRecipient);
        require!(receiver_slot.sender == ctx.accounts.sender.key(), ShrubSendError::UnauthorizedSender);
        require!(sender_slot.amount == receiver_slot.amount, ShrubSendError::AmountMismatch);
        require!(sender_slot.code_hash == receiver_slot.code_hash, ShrubSendError::CodeHashMismatch);

        // Check if attempts exhausted (allow recall after max attempts) or sender wants to recall
        // For security, allow recall either:
        // 1. Immediately by sender (sender control)
        // 2. After recipient has exhausted attempts (safety net)
        // This gives sender master control while providing recipient fair attempts
        
        // Transfer funds from escrow back to sender
        let amount = sender_slot.amount;
        let sender_key = ctx.accounts.sender.key();
        let recipient_key = ctx.accounts.recipient.key();
        let seeds = &[b"escrow", sender_key.as_ref(), recipient_key.as_ref(), &[escrow_bump]];
        let signer = &[&seeds[..]];
        
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                Transfer {
                    from: ctx.accounts.escrow_token_account.to_account_info(),
                    to: ctx.accounts.sender_token_account.to_account_info(),
                    authority: ctx.accounts.escrow.to_account_info(),
                },
                signer,
            ),
            amount,
        )?;

        // Mark slots inactive
        sender_slot.active = false;
        receiver_slot.active = false;

        // Clear commit hashes
        sender_slot.current_commit_hash = None;
        receiver_slot.current_commit_hash = None;

        msg!("Funds recalled from sender slot {} to receiver slot {}", sender_slot_index, receiver_slot_index);
        Ok(())
    }
}

// Account contexts...
#[derive(Accounts)]
pub struct InitializeSenderRegistry<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    #[account(
        init,
        payer = user,
        space = 8 + SenderRegistry::INIT_SPACE,
        seeds = [b"sender", user.key().as_ref()],
        bump
    )]
    pub sender_registry: Account<'info, SenderRegistry>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct InitializeReceiverRegistry<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    #[account(
        init,
        payer = user,
        space = 8 + ReceiverRegistry::INIT_SPACE,
        seeds = [b"receiver", user.key().as_ref()],
        bump
    )]
    pub receiver_registry: Account<'info, ReceiverRegistry>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(amount: u64, code_hash: [u8; 32])]
pub struct SendTransfer<'info> {
    #[account(mut)]
    pub sender: Signer<'info>,
    /// CHECK: Safe, recipient validation in instruction
    pub recipient: AccountInfo<'info>,
    pub mint: Account<'info, Mint>,
    
    #[account(
        init_if_needed,
        payer = sender,
        space = 8 + SenderRegistry::INIT_SPACE,
        seeds = [b"sender", sender.key().as_ref()],
        bump
    )]
    pub sender_registry: Box<Account<'info, SenderRegistry>>,
    
    #[account(
        init_if_needed,
        payer = sender,
        space = 8 + ReceiverRegistry::INIT_SPACE,
        seeds = [b"receiver", recipient.key().as_ref()],
        bump
    )]
    pub receiver_registry: Box<Account<'info, ReceiverRegistry>>,
    
    #[account(
        init_if_needed,
        payer = sender,
        space = 8 + EscrowAccount::INIT_SPACE,
        seeds = [b"escrow", sender.key().as_ref(), recipient.key().as_ref()],
        bump
    )]
    pub escrow: Account<'info, EscrowAccount>,
    
    #[account(mut, constraint = sender_token_account.owner == sender.key(), constraint = sender_token_account.mint == mint.key())]
    pub sender_token_account: Account<'info, TokenAccount>,
    
    #[account(mut, constraint = fee_collector_token_account.mint == mint.key())]
    pub fee_collector_token_account: Account<'info, TokenAccount>,
    
    #[account(init_if_needed, payer = sender, associated_token::mint = mint, associated_token::authority = escrow)]
    pub escrow_token_account: Account<'info, TokenAccount>,
    
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(sender_slot_index: u8, receiver_slot_index: u8, commit_hash: [u8; 32])]
pub struct CommitTransfer<'info> {
    #[account(mut)]
    pub recipient: Signer<'info>,
    #[account(mut, seeds = [b"sender", sender.key().as_ref()], bump)]
    pub sender_registry: Box<Account<'info, SenderRegistry>>,
    #[account(mut, seeds = [b"receiver", recipient.key().as_ref()], bump)]
    pub receiver_registry: Box<Account<'info, ReceiverRegistry>>,
    /// CHECK: Safe, sender validation in instruction
    pub sender: AccountInfo<'info>,
}

#[derive(Accounts)]
#[instruction(sender_slot_index: u8, receiver_slot_index: u8, original_code: String, nonce: u64, commit_hash: [u8; 32])]
pub struct RevealTransfer<'info> {
    #[account(mut)]
    pub recipient: Signer<'info>,
    pub mint: Account<'info, Mint>,
    
    #[account(mut, seeds = [b"sender", sender.key().as_ref()], bump)]
    pub sender_registry: Box<Account<'info, SenderRegistry>>,
    
    #[account(mut, seeds = [b"receiver", recipient.key().as_ref()], bump)]
    pub receiver_registry: Box<Account<'info, ReceiverRegistry>>,
    
    #[account(mut, seeds = [b"escrow", sender.key().as_ref(), recipient.key().as_ref()], bump)]
    pub escrow: Account<'info, EscrowAccount>,
    
    #[account(mut, constraint = escrow_token_account.owner == escrow.key(), constraint = escrow_token_account.mint == mint.key())]
    pub escrow_token_account: Account<'info, TokenAccount>,
    
    #[account(init_if_needed, payer = recipient, associated_token::mint = mint, associated_token::authority = recipient)]
    pub recipient_token_account: Account<'info, TokenAccount>,
    
    #[account(mut, constraint = sender_token_account.mint == mint.key())]
    pub sender_token_account: Account<'info, TokenAccount>,
    
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    pub rent: Sysvar<'info, Rent>,
    /// CHECK: Safe, sender validation in instruction
    pub sender: AccountInfo<'info>,
}

#[derive(Accounts)]
#[instruction(sender_slot_index: u8, receiver_slot_index: u8, escrow_bump: u8)]
pub struct RecallFunds<'info> {
    #[account(mut)]
    pub sender: Signer<'info>,
    /// CHECK: Safe, recipient validation done in instruction
    pub recipient: AccountInfo<'info>,
    pub mint: Account<'info, Mint>,
    
    #[account(mut, seeds = [b"sender", sender.key().as_ref()], bump)]
    pub sender_registry: Box<Account<'info, SenderRegistry>>,
    
    #[account(mut, seeds = [b"receiver", recipient.key().as_ref()], bump)]
    pub receiver_registry: Box<Account<'info, ReceiverRegistry>>,
    
    #[account(mut, seeds = [b"escrow", sender.key().as_ref(), recipient.key().as_ref()], bump = escrow_bump)]
    pub escrow: Account<'info, EscrowAccount>,
    
    #[account(mut, constraint = escrow_token_account.owner == escrow.key(), constraint = escrow_token_account.mint == mint.key())]
    pub escrow_token_account: Account<'info, TokenAccount>,
    
    #[account(mut, constraint = sender_token_account.owner == sender.key(), constraint = sender_token_account.mint == mint.key())]
    pub sender_token_account: Account<'info, TokenAccount>,
    
    pub token_program: Program<'info, Token>,
}


// Account structures
#[account]
#[derive(InitSpace)]
pub struct SenderRegistry {
    pub slots: [SenderSlot; MAX_REGISTRY_SLOTS],
}

#[account]
#[derive(InitSpace)]
pub struct ReceiverRegistry {
    pub slots: [ReceiverSlot; MAX_REGISTRY_SLOTS],
}

#[account]
#[derive(InitSpace)]
pub struct EscrowAccount {
    pub bump: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, InitSpace, Copy)]
pub struct SenderSlot {
    pub recipient: Pubkey,
    pub amount: u64,
    pub code_hash: [u8; 32],
    pub attempts: u8,
    pub active: bool,
    pub current_commit_hash: Option<[u8; 32]>,
}

impl Default for SenderSlot {
    fn default() -> Self {
        Self {
            recipient: Pubkey::default(),
            amount: 0,
            code_hash: [0; 32],
            attempts: 0,
            active: false,
            current_commit_hash: None,
        }
    }
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, InitSpace, Copy)]
pub struct ReceiverSlot {
    pub sender: Pubkey,
    pub amount: u64,
    pub code_hash: [u8; 32],
    pub attempts: u8,
    pub active: bool,
    pub current_commit_hash: Option<[u8; 32]>,
}

impl Default for ReceiverSlot {
    fn default() -> Self {
        Self {
            sender: Pubkey::default(),
            amount: 0,
            code_hash: [0; 32],
            attempts: 0,
            active: false,
            current_commit_hash: None,
        }
    }
}

#[error_code]
pub enum ShrubSendError {
    #[msg("Registry is full (13 slots max)")]
    RegistryFull,
    #[msg("Invalid slot index")]
    InvalidSlotIndex,
    #[msg("Slot is not active")]
    SlotNotActive,
    #[msg("Unauthorized recipient")]
    UnauthorizedRecipient,
    #[msg("Unauthorized sender")]
    UnauthorizedSender,
    #[msg("All attempts have been exhausted")]
    AttemptsExhausted,
    #[msg("No commit found")]
    NoCommitFound,
    #[msg("Invalid reveal - does not match commit")]
    InvalidReveal,
    #[msg("Invalid code provided")]
    InvalidCode,
    #[msg("Arithmetic overflow")]
    Overflow,
    #[msg("Insufficient amount")]
    InsufficientAmount,
    #[msg("Amount too small (minimum 0.001 USDC)")]
    AmountTooSmall,
    #[msg("Amount too large (maximum 1M USDC)")]
    AmountTooLarge,
    #[msg("Invalid code hash (cannot be empty)")]
    InvalidCodeHash,
    #[msg("Registry not initialized - please initialize first")]
    RegistryNotInitialized,
    #[msg("Amount mismatch between sender and receiver slots")]
    AmountMismatch,
    #[msg("Code hash mismatch between sender and receiver slots")]
    CodeHashMismatch,
    #[msg("Invalid bump seed provided")]
    InvalidBumpSeed,
}